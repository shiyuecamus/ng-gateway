#!/usr/bin/env python3.13
"""Capture a separate selected test HIR scope against the real workspace Release."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
from urllib.request import urlopen

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from build_receipt import (
    external_inputs,
    input_paths,
    source_identity,
    toolchain,
    workspace_inputs,
    workspace_test_readback,
)
from check import DIRECTORY, ROOT, digest, require, source_bindings_identity, unique_object
from execution import execute, save

ME = Path(__file__).resolve()
EVIDENCE_ENV = "NG_GATEWAY_NATIVE_TEST_MACRO_EVIDENCE"
PIN_ENV = "NG_GATEWAY_UPSTREAM_TOKIO_PIN_EVIDENCE"
PIN_COMPILER = {
    "host: aarch64-apple-darwin",
    "commit-hash: 58cf8f9c35b355199727627d07ae34a4e2846d67",
}
# The Rust verifier independently authenticates both published archives, their selected
# source files, the compiled Cargo units and the specialization of this Tokio test wrapper.
PIN_ARCHIVES = (
    ("tokio", "1.53.3", "ce3335fa71841cda333a58d7615b03901380ecf09d59b3296d21f8bbac0dde4e"),
    ("tokio-macros", "2.7.2", "78773a2a397f451582ce068015985c33193cf6dea8b74d2a639fe457b2f07b0e"),
)
MODE = {
    "target": None,
    "no_default_features": False,
    "all_targets": True,
    "test_cfg": True,
}
FILES = {
    "ng-gateway-core/tests/unit/northward/native_observer.rs",
    "ng-gateway-core/tests/unit/southward/native_transport_meter.rs",
    *{f"ng-gateway-native/tests/{name}.rs" for name in
      ("budget_callbacks", "factory_ownership", "native_residency", "native_snapshot_cache")},
    *{f"ng-gateway-sdk/tests/unit/ffi/{name}.rs" for name in
      ("native_point_patch", "native_point_sample", "native_scalar", "operation")},
}


def read(path):
    return json.loads(path.read_bytes(), object_pairs_hook=unique_object)


def reference(path):
    require(path.is_file() and ROOT in path.parents and path.resolve(strict=True) == path,
            f"Expected a canonical file within the checkout: {path}")
    return {"path": path.relative_to(ROOT).as_posix(), "sha256": digest(path)}


def bounds(span):
    return {"start": span["byte_start"], "end": span["byte_end"]}


def request_for(architecture, features):
    require(architecture["phase"] == "P01" and architecture["scope"] in
            {"first_party_architecture", "function_review_audit"}
            and architecture["coverage"] in {"incomplete", "complete"},
            "Expected the normal architecture source inventory for this checkout")
    files = {}
    calls = set()
    for candidate in architecture["native_macro_candidates"]:
        file = candidate["file"]
        if file not in FILES:
            continue
        item = candidate["native_item"]
        require(item is not None and len(candidate["unsafe_keywords"]) == 1
                and not candidate["unparsed_inputs"], f"Selected macro candidate changed: {file}")
        callee = bounds(candidate["callee"])
        identity = (file, callee["start"], callee["end"])
        require(identity not in calls, f"Duplicate authored macro invocation: {identity}")
        calls.add(identity)
        spec = files.setdefault(file, [{"kind": "module_contexts"}])
        spec.append({"kind": "expand_macro", "span": callee, "native_blocks": True})
    require(set(files) == FILES and calls, "The selected test files do not all have authored macro inputs")
    return {"workspace": str(ROOT), **MODE, "features": features,
            "files": [{"file": file, "queries": queries} for file, queries in sorted(files.items())]}


def include_attribute_owners(request, report):
    """Request each procedural parent identified by the real test compiler."""
    require(all(report.get(key) == request[key] for key in (*MODE, "features")),
            "Native macro discovery returned a different compiler mode")
    observed = {row["file"]: row["results"] for row in report["files"]}
    requested = {row["file"] for row in request["files"]}
    require(len(observed) == len(report["files"]) and observed.keys() == requested,
            "Native macro discovery returned different files")
    files = []
    for file in request["files"]:
        queries = file["queries"]
        results = observed[file["file"]]
        require(len(results) == len(queries) and results[0]["kind"] == "module_contexts",
                "Native macro discovery omitted a requested result")
        owners = set()
        for query, fact in zip(queries[1:], results[1:], strict=True):
            span = query["span"]
            require(query["kind"] == "expand_macro" and fact["kind"] == "expanded_macro" and fact["span"] == span,
                    "Native macro discovery returned a different call site")
            if owner := fact.get("attribute_item"):
                require(owner["start"] <= span["start"] < span["end"] <= owner["end"],
                        "A discovered procedural parent does not contain the requested call site")
                owners.add((owner["start"], owner["end"]))
        parents = [{"kind": "expand_attribute", "span": {"start": start, "end": end}, "native_blocks": True}
                   for start, end in sorted(owners)]
        files.append({**file, "queries": [*queries, *parents]})
    return {**request, "files": files}


def case_key(declaration):
    return tuple(declaration[k] for k in ("package", "target", "source", "case"))


def macro_declarations(architecture):
    """Keep the behavior obligations attached to these exact authored macro items."""
    items = {(row["file"], row["native_item"]["byte_start"], row["native_item"]["byte_end"])
             for row in architecture["native_macro_candidates"] if row["file"] in FILES}
    registry = read(DIRECTORY / "architecture/native-boundary-reviews.json")
    selected = {}
    for review in registry["reviews"]:
        owner = (review["file"], review["item"]["start"], review["item"]["end"])
        if owner in items:
            require(owner not in selected and review["tests"], f"Ambiguous or empty macro owner: {owner}")
            selected[owner] = {case_key(case) for case in review["tests"]}
    require(items and selected.keys() == items, "A test macro owner lacks a matching current native review")
    return set().union(*selected.values())


def test_features(declarations, event_path):
    """Ask HIR for the features actually compiled into each selected workspace test unit."""
    roots = {(str(ROOT / source), target): package for package, target, source, _ in declarations}
    observed = {}
    features = {"serde_json/arbitrary_precision"}
    with event_path.open("rb") as stream:
        for line in stream:
            event = json.loads(line)
            if event.get("reason") != "compiler-artifact" or not event.get("executable") or not event["profile"]["test"]:
                continue
            target = event["target"]
            unit = target["name"] if {"test", "bin", "example", "bench"}.intersection(target["kind"]) else "lib"
            key = (target["src_path"], unit)
            if key in roots:
                require(key not in observed, f"Ambiguous test macro Cargo unit: {key}")
                observed[key] = event["executable"]
                features.update(f"{roots[key]}/{name}" for name in event["features"])
    require(observed.keys() == roots.keys(), "The Release omitted a declared test macro Cargo unit")
    return sorted(features)


def selected_behavior(required, catalogue, build, events):
    """Select the actual exact libtest witnesses of the authored macro owners in this build."""
    records = read(catalogue)
    require(records["schema_version"] == 1 and records["cargo_events"] == events,
            "Test macro witnesses come from another Cargo event stream")
    witnesses = {}
    for row in records["cases"]:
        key = case_key(row["declaration"])
        if key not in required:
            continue
        witness = row["witness"]
        require(key not in witnesses and witness["case"] == key[-1] and witness["build"] == build,
                f"Test macro witness has a duplicate, wrong selector or another Release: {key}")
        witnesses[key] = witness
    missing = required - witnesses.keys()
    require(not missing, f"Missing exact test macro behavior: {sorted(missing)}")
    return [witnesses[key] for key in sorted(required)]


def upstream_archives(output):
    """Stage authenticated upstream crate bytes only for the duration of this verification."""
    cache = Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo") / "registry/cache"
    result = {"schema_version": 1}
    for package, version, expected in PIN_ARCHIVES:
        filename = f"{package}-{version}.crate"
        archive = output / filename
        cached = next((p for p in sorted(cache.glob(f"*/{filename}"))
                       if p.is_file() and digest(p) == expected), None)
        if cached is not None:
            shutil.copyfile(cached, archive)
        else:
            require(os.environ.get("CARGO_NET_OFFLINE", "").lower() != "true",
                    f"Offline Cargo cache lacks the reviewed {filename}")
            with urlopen(f"https://static.crates.io/crates/{package}/{filename}", timeout=20) as response:
                contents = response.read(16 * 1024 * 1024 + 1)
            require(len(contents) <= 16 * 1024 * 1024, f"Unexpected upstream archive size for {filename}")
            archive.write_bytes(contents)
        artifact = reference(archive)
        require(artifact["sha256"] == expected, f"Upstream archive differs from the reviewed {filename}")
        result[package.replace("-", "_")] = artifact
    index = output / "tokio-pin.json"
    save(index, result)
    return index


def capture_for_release(*, tool, build, architecture, catalogue, output, behavior=None):
    """Bind selected test HIR and exact behavior to the same normal workspace Release."""
    tool = tool.resolve(strict=True)
    build_path = build.resolve(strict=True)
    architecture = read(architecture.resolve(strict=True)) if isinstance(architecture, Path) else architecture
    out = output.resolve()
    require(ROOT in out.parents and not out.exists(), "Use a new independent test macro output")
    out.mkdir()
    build = read(build_path)
    event_path = build_path.with_name("cargo-artifacts.stdout")
    require(build["root"] == str(ROOT) and build["feature_selection"] == "all-features"
            and build["profile"] == "release" and "--no-fail-fast" in build["command"]
            and build["cargo_events_sha256"] == digest(event_path), "Expected the shared workspace Release")
    workspace_test_readback(build_path.parent, build, event_path)
    before = workspace_inputs(out / "source-before", input_paths())
    require(before == build["inputs_sha256"] and source_identity(before) == build["source_sha256"]
            and source_bindings_identity() == build["source_bindings_sha256"]
            and before[ME.relative_to(ROOT).as_posix()] == digest(ME)
            and toolchain() == build["toolchain"] and external_inputs() == build["external_inputs"],
            "This capture and its driver must share the actual current Cargo sources")
    fixed = {
        "build": reference(build_path),
        "cargo_events": reference(event_path),
        "cargo_terminal": reference(build_path.with_name("cargo-terminal.json")),
        "workspace_tests": reference(build_path.with_name("workspace-tests.json")),
        "semantic_tool": reference(tool),
    }
    request = out / "request.json"
    declarations = macro_declarations(architecture)
    selection = request_for(architecture, test_features(declarations, event_path))
    discovery = out / "attribute-discovery"
    discovery.mkdir()
    initial = discovery / "request.json"
    save(initial, selection)
    probe = [sys.executable, "-B", str(ME), "--worker", str(tool), str(initial)]
    terminal = execute(probe, discovery, Path(build["target"]), 750, separate_stderr=True)
    save(discovery / "terminal.json", terminal)
    require(terminal["state"] == "PASSED", "The actual test compiler could not discover macro owners")
    save(request, include_attribute_owners(selection, read(discovery / "command.log")))
    fixed["request"] = reference(request)
    if catalogue is not None:
        require(behavior is None, "Select exact native witnesses from one input")
        behavior = selected_behavior(declarations, catalogue, fixed["build"], fixed["cargo_events"])
    else:
        behavior = [] if behavior is None else read(behavior.resolve(strict=True))
    require(isinstance(behavior, list), "Provide actual test witness records as a JSON array")
    pin = upstream_archives(out) if PIN_COMPILER.issubset(build["toolchain"].splitlines()) else None
    command = [sys.executable, "-B", str(ME), "--worker", str(tool), str(request)]
    semantic = execute(command, out, Path(build["target"]), 750, separate_stderr=True)
    save(out / "terminal.json", semantic)
    require(semantic["state"] == "PASSED", "The actual selected test HIR capture failed")
    require(before == workspace_inputs(out / "source-after", input_paths())
            and toolchain() == build["toolchain"] and external_inputs() == build["external_inputs"]
            and source_bindings_identity() == build["source_bindings_sha256"]
            and all(digest(ROOT / v["path"]) == v["sha256"] for v in fixed.values()),
            "Test macro inputs changed while the actual compiler ran")
    manifest = out / "workspace-inputs.json"
    save(manifest, {"phase": "P01", "source_scope": "workspace_rust_and_cargo", "inputs_sha256": before})
    evidence = out / "native-test-macros.json"
    save(evidence, {
        "schema_version": 1,
        **fixed,
        "semantic_terminal": reference(out / "terminal.json"),
        "raw": reference(out / "command.log"),
        "source_manifest": reference(manifest),
        "behavior": behavior,
    })
    result = {EVIDENCE_ENV: evidence.relative_to(ROOT).as_posix()}
    if pin is not None:
        result[PIN_ENV] = pin.relative_to(ROOT).as_posix()
    return result


def main():
    if sys.argv[1:2] == ["--worker"]:
        _, _, tool, request = sys.argv
        with Path(request).open("rb") as source:
            return subprocess.run([tool], cwd=ROOT, stdin=source, check=False).returncode
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tool", type=Path, required=True)
    parser.add_argument("--build", type=Path, required=True)
    parser.add_argument("--architecture", type=Path, required=True)
    evidence = parser.add_mutually_exclusive_group()
    evidence.add_argument("--behavior", type=Path)
    evidence.add_argument("--catalogue", type=Path)
    parser.add_argument("output", type=Path)
    capture_for_release(**vars(parser.parse_args()))
    return 0


if __name__ == "__main__":
    sys.exit(main())
