#!/usr/bin/env python3.13
"""Capture selected semantic scopes from one actual Cargo and HIR execution."""

import argparse
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from tempfile import TemporaryDirectory
import tomllib

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from check import DIRECTORY, ROOT, digest, require
from catalogue import read_json
from build_receipt import BuildReceipt, build_events, workspace_inputs
from architecture.capture_native_test_macros import MODE as TEST_MODE
from command_receipt import command_inputs
from execution import MAXIMUM_LOG_BYTES, run_recorded

SCOPE_NAME = re.compile(r"[a-z]+(?:-[a-z]+)*")
ANALYSIS_TIMEOUT_SECONDS = 750
FIXTURE_TIMEOUT_SECONDS = 1200
SEMANTIC_FIXTURES = ROOT / "ng-gateway-xtask/semantic/tests"
POLICY_FIXTURES = ROOT / "ng-gateway-xtask/tests/fixtures/policy"
RULES = DIRECTORY / "architecture/semantic.toml"
SEMANTIC_WORKSPACE = ROOT / "ng-gateway-xtask/semantic"


def main_path(path):
    """Resolve a file without accepting alias paths or another worktree."""
    path = ROOT / path
    require(path.is_relative_to(ROOT) and path.resolve(strict=True) == path and path.is_file(),
            f"Invalid main-worktree input: {path}")
    return path


def module_layout_scope(selected=None, *, workspace=ROOT):
    """Query every first-party product root declared by the locked Cargo workspace."""
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], cwd=workspace, timeout=45,
    ))
    packages = metadata["packages"]
    require(Path(metadata["workspace_root"]) == workspace and metadata["workspace_members"]
            and {package["id"] for package in packages} == set(metadata["workspace_members"]),
            "Module layout requires the complete product Cargo workspace")
    sources, roots = set(), set()
    for package in packages:
        manifest = main_path(package["manifest_path"]).relative_to(ROOT)
        if manifest.parts[0] == "third-party":
            continue
        sources.add(manifest.as_posix())
        for target in package["targets"]:
            roots.add(main_path(target["src_path"]).relative_to(ROOT).as_posix())
    if selected is not None:
        require(set(selected) <= roots, "Release tests contain an undeclared first-party Cargo root")
        roots = set(selected)
    require(roots, "Cargo did not declare any selected first-party module layout roots")
    return {"sources": sorted(sources), "files": [
        {"file": name, "queries": [{"kind": "crate_module_layouts"}]} for name in sorted(roots)
    ]}


def rust_use_sites_scope(layout, *, audit_tools=False):
    """Select exactly the Cargo roots of the corresponding layout proof."""
    analyzer = "ng-gateway-xtask/semantic/src/"
    tool = module_layout_scope(workspace=SEMANTIC_WORKSPACE) if audit_tools else {"files": [], "sources": []}
    return {
        "sources": sorted({
            *layout["sources"], *tool["sources"], analyzer + "rust_use_sites.rs", analyzer + "body_test_macros.rs",
        }),
        "files": [{"file": entry["file"], "queries": [{"kind": "crate_rust_use_sites"}]}
                  for entry in [*layout["files"], *tool["files"]]],
    }


SITE_KINDS = {
    "expand_macro": "macro", "resolve_call": "call", "resolve_method": "method",
    "resolve_type": "type", "resolve_path": "path", "inspect_function_body": "body",
    "inspect_serde_flow": "body", "inspect_error_conversion": "impl",
}


def syntax_inventory(paths, inspector=None):
    if inspector is None:
        binary = os.environ.get("NG_GATEWAY_VERIFIER")
        inspector = [binary] if binary else ["cargo", "xtask"]
    raw = subprocess.check_output([*inspector, "verify", "discover", *paths], cwd=ROOT, timeout=300)
    require(len(raw) <= MAXIMUM_LOG_BYTES, "Syntax inventory exceeds verification budget")
    discovered = [json.loads(line) for line in raw.splitlines()]
    require([name for name, _ in discovered] == paths, "Incomplete or repeated syntax inventory")
    return dict(discovered)


def discover_scopes(registry, *, inspector=None):
    """Use Rust syntax to select actual methods, calls, declarations and macro invocations."""
    scopes = tomllib.loads(registry.read_text())["scopes"]
    paths = sorted({entry["file"] for group in scopes.values() for entry in group["targets"]
                    if any("symbol" in query for query in entry["checks"])})
    inventory = syntax_inventory(paths, inspector)
    selected = {}
    for name, group in scopes.items():
        files = []
        for target in group["targets"]:
            file = target["file"]
            queries = []
            for specification in target["checks"]:
                query = dict(specification)
                if "symbol" not in query:
                    require(query["kind"] not in SITE_KINDS, "Missing required semantic selector")
                    queries.append(query)
                    continue
                symbol, owner = query.pop("symbol"), query.pop("owner", None)
                matches = [site for site in inventory[file] if site["kind"] == SITE_KINDS[query["kind"]]
                           and site["name"] == symbol and (owner is None or owner == site["owner"])]
                count = query.pop("count", 1)
                require(type(count) is int and count > 0 and len(matches) == count,
                        f"Missing or ambiguous semantic selector {name}/{file}: {owner}/{symbol}")
                indices = query.pop("indices", list(range(count)))
                require(indices and len(set(indices)) == len(indices)
                        and all(type(index) is int and 0 <= index < count for index in indices),
                        f"Invalid selector cardinality in {file}")
                for index in indices:
                    item = matches[index]
                    queries.append({**query, "span": {"start": item["start"], "end": item["end"]}})
            files.append({"file": file, "queries": queries})
        selected[name] = {"sources": group["sources"], "files": files}
    return {"scopes": selected}


def make_request(registry):
    """Combine scopes and retain the exact positions of their results."""
    require(set(registry) == {"scopes"} and registry["scopes"], "No semantic scopes were registered")
    files = {}
    selections = {}
    callees = {}
    for scope, row in registry["scopes"].items():
        require(SCOPE_NAME.fullmatch(scope) and set(row) == {"sources", "files"},
                f"Invalid semantic scope: {scope}")
        sources = {main_path(Path(source)) for source in row["sources"]}
        sources.update((ROOT / "Cargo.lock", ROOT / "rust-toolchain.toml",
                        ROOT / "ng-gateway-xtask/semantic/src/main.rs"))
        positions = {}
        for entry in row["files"]:
            file = entry["file"]
            require(set(entry) == {"file", "queries"} and file not in positions and entry["queries"],
                    f"Invalid file selection for {scope}: {file}")
            if scope == "function-callers":
                require(all("expect_callee" in query for query in entry["queries"]),
                        f"A reviewed caller has no expected definition in {file}")
            sources.add(main_path(Path(file)))
            queries = files.setdefault(file, [])
            start = len(queries)
            for query in entry["queries"]:
                if "expect_callee" in query:
                    query = dict(query)
                    callee = query.pop("expect_callee")
                    require(query.get("kind") in {"resolve_call", "resolve_method"} and isinstance(callee, dict)
                            and set(callee) == {"crate_root", "definition"}
                            and isinstance(callee["crate_root"], str) and not Path(callee["crate_root"]).is_absolute()
                            and isinstance(callee["definition"], str) and callee["definition"].strip(),
                            f"Invalid expected function at a call site in {file}")
                    crate_root = main_path(Path(callee["crate_root"]))
                    sources.add(crate_root)
                    callees[file, len(queries)] = (str(crate_root), callee["definition"])
                queries.append(query)
            positions[file] = slice(start, len(queries))
        require(positions, f"No semantic queries for {scope}")
        selections[scope] = (sources, positions)
    request = {"workspace": str(ROOT), "files": [
        {"file": file, "queries": queries} for file, queries in files.items()
    ]}
    return request, selections, callees


def verify_callees(request, results, callees):
    """Check that each reviewed product call still resolves to its intended definition."""
    queries = {file["file"]: file["queries"] for file in request["files"]}
    for (name, index), expected in callees.items():
        query = queries[name][index]
        span = query["span"]
        actual = results[name][index]
        if query["kind"] == "resolve_method":
            require(actual.get("kind") == "resolved_method", f"Missing compiled method in {name}")
            target = actual["crate_root"], f"{actual['definition']}::{actual['name']}"
        else:
            callee = actual.get("callee", {})
            require(actual.get("kind") == "resolved_call" and callee.get("kind") == "function",
                    f"Missing compiled function call in {name}")
            target = callee["crate_root"], callee["definition"]
        require(actual.get("span") == span and target == expected,
                f"Call at {name}:{span['start']} resolves to {target}, expected {expected}")


def write_json(path, contents):
    """Publish a new evidence artifact at an unused path."""
    with path.open("x") as stream:
        json.dump(contents, stream, indent=2)
        stream.write("\n")


def qualify(tool, output):
    facts = output / "rule-qualifications.json"
    task = output / "rule-qualification"
    sdk = output / "sdk-use-sites"
    command = [sys.executable, "-B", str(SEMANTIC_FIXTURES / "qualify.py"), str(tool),
               "--suite", "complete", "--rule-results", str(facts), "--sdk-use-sites", str(sdk)]
    try:
        status, _ = run_recorded(command, task, timeout=FIXTURE_TIMEOUT_SECONDS)
    except subprocess.TimeoutExpired:
        status = None
    if status != 0:
        print(f"Independent compiler fixtures did not pass (exit {status})", flush=True)
    return {"argv": command, "cwd": str(ROOT), "exit_code": status,
            "stdout_sha256": digest(task.with_suffix(".stdout")),
            "stderr_sha256": digest(task.with_suffix(".stderr")),
            "qualifications_sha256": digest(facts) if status == 0 and facts.is_file() else None,
            "sdk_use_sites_sha256": digest(sdk / "terminal.json") if status == 0 else None}


def capture(tool, registry, output, *, qualify_rules=False, mode=None, test_scopes=None):
    """Run the semantic tool on stable inputs before exposing scoped reports."""
    require(registry.stat().st_size <= MAXIMUM_LOG_BYTES, "Semantic query registry exceeds its read limit")
    configuration = {"scopes": test_scopes} if mode is not None else discover_scopes(registry)
    if qualify_rules:
        require(mode is None and "module-layout" not in configuration["scopes"],
                "Default module-layout roots come directly from Cargo")
        configuration["scopes"]["module-layout"] = module_layout_scope()
        configuration["scopes"]["use-sites"] = rust_use_sites_scope(configuration["scopes"]["module-layout"],
                                                                  audit_tools=True)
    if mode is not None:
        test_identity = read_json(output / "test-layout-mode.json")
        require(test_identity["mode"] == mode, "Test layout mode changed before compilation")
        configuration["scopes"]["module-layout-tests"] = module_layout_scope(test_identity["test_units"])
        configuration["scopes"]["use-sites-tests"] = rust_use_sites_scope(
            configuration["scopes"]["module-layout-tests"], audit_tools=True)
    request, selections, callees = make_request(
        configuration if mode is None else {"scopes": configuration["scopes"]}
    )
    if mode is not None:
        request.update(mode)
    if qualify_rules or mode is not None:
        request["additional_workspaces"] = [SEMANTIC_WORKSPACE.relative_to(ROOT).as_posix()]
    required = {Path(__file__).resolve(), registry, ROOT / "Cargo.toml",
                ROOT / ".cargo/config.toml", ROOT / "ng-gateway-xtask/semantic/Cargo.lock",
                ROOT / "ng-gateway-sdk/boot-contract", DIRECTORY / "check.py",
                DIRECTORY / "catalogue.py", DIRECTORY / "rust_cases.py"}
    for sources, _ in selections.values():
        required.update(sources)
    if qualify_rules:
        required.update(path for path in command_inputs("architecture")
                        if path.is_relative_to(SEMANTIC_FIXTURES) or path.is_relative_to(POLICY_FIXTURES))
        required.add(DIRECTORY / "release/sdk_staging.py")
    before = workspace_inputs(output / "source-tree-before", required)
    executable_sha = digest(tool)
    for file in request["files"]:
        source_path = ROOT / file["file"]
        source = source_path.read_bytes()
        require(sha256(source).hexdigest() == before[file["file"]],
                f"Semantic query input changed: {file['file']}")
        require(all("site" not in query for query in file["queries"]), "Text-anchored queries are not supported")

    request_path = output / "request.json"
    inference = output / "inference.json"
    write_json(request_path, request)
    with request_path.open("rb") as stdin, inference.open("xb") as stdout, \
            (output / "analysis.stderr.log").open("xb") as stderr:
        completed = subprocess.run([str(tool)], cwd=ROOT, stdin=stdin, stdout=stdout, stderr=stderr,
                                   check=False, timeout=ANALYSIS_TIMEOUT_SECONDS)
    if completed.returncode:
        diagnostic = (output / "analysis.stderr.log").read_text(errors="replace").rpartition("\nError: ")[2]
        detail = " ".join(diagnostic.strip().splitlines()[-4:]) if diagnostic else ""
        raise ValueError(f"Semantic analysis failed with exit {completed.returncode} {detail}".rstrip())
    require(inference.stat().st_size <= MAXIMUM_LOG_BYTES, "Semantic inference exceeds its read limit")
    qualification = qualify(tool, output) if qualify_rules else None
    require(before == workspace_inputs(output / "source-tree-after", required)
            and digest(tool) == executable_sha, "Semantic compilation inputs changed during analysis")

    output_data = read_json(inference)
    raw_files = output_data.pop("files")
    expected = [(row["file"], len(row["queries"])) for row in request["files"]]
    require([(row["file"], len(row["results"])) for row in raw_files] == expected,
            "Semantic inference omits or repeats requested files or results")
    results = {row["file"]: row["results"] for row in raw_files}
    verify_callees(request, results, callees)

    manifest = output / "workspace-inputs.json"
    write_json(manifest, {"suite": "foundation", "source_scope": "workspace_rust_and_cargo",
                          "inputs_sha256": before})
    identity = {
        "compiler_run_path": inference.relative_to(ROOT).as_posix(),
        "compiler_run_sha256": digest(inference),
        "semantic_executable_path": tool.relative_to(ROOT).as_posix(),
        "semantic_executable_sha256": executable_sha,
        "source_manifest_path": manifest.relative_to(ROOT).as_posix(),
        "source_manifest_sha256": digest(manifest),
    }
    if qualification is not None:
        write_json(output / "rule-qualification-terminal.json", {**identity, **qualification})
    for scope, (sources, positions) in selections.items():
        relative_paths = sorted(path.relative_to(ROOT).as_posix() for path in sources)
        scoped = [{"file": file, "results": results[file][indices]} for file, indices in positions.items()]
        write_json(output / f"{scope}.json", {
            **identity,
            "source_sha256": {path: before[path] for path in relative_paths},
            "report": {**output_data, "files": scoped},
        })
        print(scope, sum(len(row["results"]) for row in scoped), "compiled queries")


def test_macro_scope(sources, test_roots):
    """Select test declarations from the AST, excluding sites already bound to the ordinary product graph."""
    default = discover_scopes(RULES)
    covered = {(item["file"], query["span"]["start"], query["span"]["end"])
               for scope in default["scopes"].values() for item in scope["files"] for query in item["queries"]
               if query["kind"] == "expand_macro"}
    # Only a prefilter. Comments and strings cannot become compiler queries.
    symbols = {"thread_local", "tokio::task_local", "decode_json_object"}
    candidates = sorted(name for name, sha in sources.items() if sha and name.endswith(".rs")
                        and not name.startswith(("third-party/", "ng-gateway-xtask/tests/fixtures/"))
                        and re.search(rb"\b(?:thread_local|task_local|decode_json_object)\b", (ROOT / name).read_bytes()))
    files, units = [], {}
    for name, inventory in syntax_inventory(candidates).items():
        queries = [{"kind": "expand_macro", "span": {"start": site["start"], "end": site["end"]}}
                   for site in inventory if site["kind"] == "macro" and site["name"] in symbols
                   and (name, site["start"], site["end"]) not in covered]
        if not queries:
            continue
        if name in test_roots:
            unit = name
        else:
            matching = [root for root, owner in test_roots.items()
                        if owner is not None and (ROOT / name).is_relative_to(owner)]
            require(len(matching) == 1, f"Missing or ambiguous Cargo test owner for {name}: {matching}")
            unit, = matching
        units[name] = unit
        files.append({"file": name, "queries": [{"kind": "module_contexts"}, *queries]})
    require(files and units.get("ng-gateway-sdk/src/measurement.rs") == "ng-gateway-sdk/src/lib.rs",
            "The isolated SDK allocation macro must have a real test consumer")
    return {"source_units": units, "scopes": {"layout-in-tests": {
        "sources": ["ng-gateway-xtask/semantic/src/expansions.rs"], "files": files,
    }}}


def test_layout_mode(output):
    """Select the actual first-party Release test roots and their compiled features."""
    build = BuildReceipt.load(output, copy_events=False)
    require(build is not None and "workspace_tests_sha256" in build.manifest
            and "--workspace" in build.manifest["command"], "Test layout requires the current workspace Release tests")
    tests, test_roots = {}, {}
    features = {"serde_json/arbitrary_precision"}
    packages = {}
    for event in build_events(build.events):
        if event["reason"] != "compiler-artifact" or not event["profile"]["test"] or not event["executable"]:
            continue
        manifest = Path(event["manifest_path"])
        if not manifest.is_relative_to(ROOT) or manifest.relative_to(ROOT).parts[0] == "third-party":
            continue
        if manifest not in packages:
            packages[manifest] = tomllib.loads(manifest.read_text())["package"]["name"]
        package = packages[manifest]
        target = event["target"]
        source = main_path(target["src_path"]).relative_to(ROOT).as_posix()
        unit = target["name"] if {"test", "bin", "example", "bench"}.intersection(target["kind"]) else "lib"
        require(source not in tests and event["executable"] in build.manifest["executables_sha256"],
                f"Ambiguous or unbound first-party Release test unit: {source}")
        test_roots[source] = manifest.parent if unit == "lib" else None
        tests[source] = {"package": package, "target": unit, "features": sorted(event["features"])}
        features.update(f"{package}/{name}" for name in event["features"])
    require(tests, "The Release did not compile any first-party test units")
    registry = test_macro_scope(build.manifest["inputs_sha256"], test_roots)
    mode = {**TEST_MODE, "features": sorted(features)}
    identity = {**build.identity, "mode": mode, "test_units": tests}
    return registry, mode, identity


def verify_test_layout(output):
    """Check the captured context against the current Release before Rust consumes it."""
    with TemporaryDirectory(prefix="verify-test-layout-", dir=output) as work:
        registry, mode, identity = test_layout_mode(Path(work))
    require(read_json(output / "test-layout-mode.json") == identity,
            "Test layout capture belongs to different Cargo units or a different Release")
    report = read_json(output / "inference.json")
    require(all(report.get(key) == value for key, value in mode.items()),
            "Test layout inference ran with different compiler flags")
    observed = {}
    macro_files = read_json(output / "layout-in-tests.json")["report"]["files"]
    for file in macro_files:
        context, *expansions = file["results"]
        require(context["kind"] == "module_contexts" and len(context["contexts"]) == 1
                and expansions and all(row["kind"] == "expanded_macro" for row in expansions),
                f"Incomplete test macro evidence for {file['file']}")
        consumer, = context["contexts"]
        require("test" in consumer["cfg_flags"] and file["file"] not in observed,
                f"Expected one compiled test consumer for {file['file']}")
        observed[file["file"]] = Path(consumer["crate_root"]).relative_to(ROOT).as_posix()
    require(observed == registry["source_units"], "Test macro consumers changed")
    units = {}
    roots = read_json(output / "module-layout-tests.json")["report"]["files"]
    for file in roots:
        name = file["file"]
        layout, = file["results"]
        require(name not in units and layout["kind"] == "crate_module_layouts",
                f"Incomplete workspace test layout for {name}")
        compiled = [crate for crate in layout["crates"] if "test" in crate["cfg_flags"]]
        require(len(compiled) == 1 and Path(compiled[0]["crate_root"]) == ROOT / name,
                f"Missing or ambiguous compiled test role for {name}")
        units[name] = sorted(compiled[0]["cfg_values"].get("feature", []))
    expected = {name: row["features"] for name, row in identity["test_units"].items()}
    require(units.keys() == expected.keys(),
            f"HIR and Release test roots differ: {sorted(units.keys() ^ expected.keys())}")
    for name, features in units.items():
        require(features == expected[name],
                f"HIR test features for {name} were {features}, actual Release selected {expected[name]}")
    return {"features": mode["features"], "unit_features": expected}


def main():
    """Bind the required inputs to the exact active workspace."""
    if sys.argv[1:2] == ["--verify-test-layout"]:
        try:
            require(len(sys.argv) == 3, "Provide one worktree test layout evidence directory")
            output = ROOT / sys.argv[2]
            require(ROOT in output.parents and output.resolve(strict=True) == output and output.is_dir(),
                    "Test macro evidence escaped the main worktree")
            print(json.dumps(verify_test_layout(output)))
        except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
            raise SystemExit(f"Test macro verification failed: {error}") from error
        return
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("registry", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--qualify-rules", action="store_true")
    parser.add_argument("--test-layout", action="store_true")
    args = parser.parse_args()
    try:
        output = ROOT / args.output
        require(ROOT in output.parents and output.is_dir() and output.resolve(strict=True) == output,
                "Semantic output must be an existing directory in the main worktree")
        registry = main_path(args.registry)
        if args.test_layout:
            require(registry == RULES and not args.qualify_rules,
                    "Test layout capture uses only the registered test macro sources")
            selection, mode, identity = test_layout_mode(output)
            write_json(output / "test-layout-mode.json", identity)
            capture(main_path(args.binary), registry, output, mode=mode, test_scopes=selection["scopes"])
            verify_test_layout(output)
        else:
            capture(main_path(args.binary), registry, output, qualify_rules=args.qualify_rules)
    except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Semantic capture failed: {error}\n")


if __name__ == "__main__":
    sys.exit(main())
