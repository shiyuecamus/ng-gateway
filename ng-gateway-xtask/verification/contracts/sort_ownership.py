#!/usr/bin/env python3.13
"""Compile independent sorting consumers against the actual Cargo Release libraries."""

import argparse
from itertools import product
import json
import sys
from pathlib import Path
import subprocess

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from build_receipt import build_events, toolchain, workspace_inputs
from check import ROOT, digest, exact_keys, require, unique_object
from execution import run_recorded, save
from fixture_inputs import materialize

FIXTURE = ROOT / "ng-gateway-xtask/tests/fixtures/policy/AR002/sort_ownership"
LIBRARIES = {"ng_gateway_domain": "ng-gateway-domain", "sea_orm": "third-party/sea-orm"}


def release_libraries(events, artifact_root):
    """Select every actual Cargo Release unit used by the independent consumers."""
    cargo = build_events(events)
    selected = {}
    for name, package in LIBRARIES.items():
        paths = {Path(path).resolve(strict=True) for row in cargo
                 if row["reason"] == "compiler-artifact" and row["target"]["name"] == name
                 and row["manifest_path"] == str(artifact_root / package / "Cargo.toml")
                 and row["target"]["kind"] == ["lib"] and not row["profile"]["test"]
                 for path in row["filenames"] if path.endswith(".rlib")}
        require(paths, f"Cargo did not select an actual library for {name}")
        selected[name] = sorted(paths)
    all_paths = {path for paths in selected.values() for path in paths}
    deps, = {path.parent for path in all_paths}
    require(deps.name == "deps" and deps.parent.name == "release", "Sorting fixture requires actual Release libraries")
    return selected, deps, {str(path): digest(path) for path in sorted(all_paths)}


def case_runs(expected, selected):
    """Enumerate the pure units and each Domain/SeaORM pair in recording order."""
    for name, case in expected.items():
        units = {"ng_gateway_domain": selected["ng_gateway_domain"]} if case is None else selected
        for index, pair in enumerate(product(*units.values()), 1):
            yield name, case, f"sort_{Path(name).stem}_{index}", dict(zip(units, pair, strict=True))


def case_result(source, case, libraries, status, raw):
    """Validate the expected rustc status, primary diagnostic and source span."""
    diagnostics = [json.loads(line, object_pairs_hook=unique_object) for line in raw.read_bytes().splitlines()]
    errors = [item for item in diagnostics if item["level"] == "error"]
    if case is None:
        require(status == 0 and not errors, f"The pure Domain sorting API did not compile: {raw}")
    else:
        coded = [item for item in errors if item["code"]]
        require(status == 1 and len(coded) == 1 and coded[0]["code"]["code"] == case["code"]
                and all(item["code"] or item["message"].startswith("aborting due to 1 previous error") for item in errors)
                and case["message"] in coded[0]["message"]
                and any(span["is_primary"] and span["file_name"] == str(source) and span["line_start"] == case["line"]
                        and any(case["source"] in line["text"] for line in span["text"])
                        for span in coded[0]["spans"]), f"Unexpected sorting rejection: {raw}")
    return {"file": source.name, "source_sha256": digest(source), "exit_code": status,
            "libraries": {library: str(path) for library, path in libraries.items()},
            "diagnostics": [item["code"]["code"] for item in errors if item["code"]], "stderr_sha256": digest(raw)}


def qualify(output, events, artifact_root=ROOT):
    """Require the clean consumer and the two precise external compiler rejections."""
    output.mkdir(parents=True)
    files = materialize(FIXTURE, output / "consumer")
    descriptor = FIXTURE / "expected.json"
    expected = json.loads(descriptor.read_bytes(), object_pairs_hook=unique_object)
    exact_keys(files, {"pure.rs", "legacy.rs", "orphan.rs"}, "sorting fixture inputs")
    exact_keys(expected, set(files), "sorting fixture expectations")
    selected, deps, initial = release_libraries(events, artifact_root)
    answers = []
    for name, case, label, libraries in case_runs(expected, selected):
        source = output / "consumer" / name
        argv = ["rustc", "--edition", "2021", "--crate-name", label, "--crate-type", "lib",
                "--emit", "metadata", "--error-format=json", "-D", "warnings", "--out-dir", str(output),
                "-L", f"dependency={deps}",
                *(arg for library, path in libraries.items() for arg in ("--extern", f"{library}={path}")), str(source)]
        log = output / label
        status, _ = run_recorded(argv, log, timeout=60)
        answers.append(case_result(source, case, libraries, status, log.with_suffix(".stderr")))
    require(all(digest(Path(path)) == sha for path, sha in initial.items()), "Sorting libraries changed during compilation")
    require(all(digest(FIXTURE / name) == digest(output / "consumer" / name) == sha for name, sha in files.items()),
            "Sorting inputs changed during compilation")
    report = {"cases": answers, "expectation_sha256": digest(descriptor), "libraries_sha256": initial,
              "cargo_events_sha256": digest(events), "toolchain": toolchain()}
    save(output / "report.json", report)
    return report


def verify_report(report, output, events, target):
    """Recompute the sort receipt from the normal worker's retained raw compiler outputs."""
    descriptor = FIXTURE / "expected.json"
    expected = json.loads(descriptor.read_bytes(), object_pairs_hook=unique_object)
    exact_keys(expected, {"pure.rs", "legacy.rs", "orphan.rs"}, "sorting fixture expectations")
    selected, deps, libraries = release_libraries(events, ROOT)
    require(target in deps.parents, "Sorting compiler units come from a different target")
    worker_report = json.loads(output("sort-ownership/report.json").read_bytes(), object_pairs_hook=unique_object)
    require(worker_report == report, "Contract report differs from its sorting worker report")
    answers = []
    for name, case, label, units in case_runs(expected, selected):
        source = output(f"sort-ownership/consumer/{name}")
        require(digest(source) == digest(FIXTURE / name), f"Sorting worker used a different consumer: {name}")
        if case is None:
            require(output(f"sort-ownership/lib{label}.rmeta").stat().st_size > 0,
                    f"Missing pure sorting compile artifact: {label}")
        raw = output(f"sort-ownership/{label}.stderr")
        answers.append(case_result(source, case, units, 0 if case is None else 1, raw))
    require(report == {"cases": answers, "expectation_sha256": digest(descriptor), "libraries_sha256": libraries,
                       "cargo_events_sha256": digest(events), "toolchain": toolchain()},
            "Sorting compiler reports omit cases or use different compiler evidence")


def main():
    """Reuse a historical Release batch for this compile-only consumer scope."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("release_receipt", type=Path)
    args = parser.parse_args()
    try:
        build = json.loads(args.release_receipt.read_bytes(), object_pairs_hook=unique_object)
        events = args.release_receipt.with_name("cargo-artifacts.stdout")
        require(build["suite"] == "foundation" and build["profile"] == "release" and build["toolchain"] == toolchain()
                and build["cargo_events_sha256"] == digest(events), "Invalid Release build for sorting inputs")
        args.output.parent.mkdir(parents=True, exist_ok=True)
        current = workspace_inputs(args.output.with_name(args.output.name + "-source").with_suffix(".log"), set())
        recorded = build["inputs_sha256"]
        def production_sources(inputs):
            """Select the actual Rust and Cargo inputs of the product compile units."""
            return {name: sha for name, sha in inputs.items() if sha is not None
                    and not name.startswith("ng-gateway-xtask/") and name != ".github/workflows/check-build.yml"}

        require(production_sources(current) == production_sources(recorded),
                "The actual production Rust or Cargo graph changed after the sorting release")
        print(qualify(args.output.resolve(), events, Path(build["root"])))
    except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Sort ownership qualification failed: {error}\n")


if __name__ == "__main__":
    main()
