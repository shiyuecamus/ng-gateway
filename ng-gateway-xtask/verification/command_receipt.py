#!/usr/bin/env python3.13
"""Record and verify terminal evidence from the public Phase-01 commands."""

import json
import os
import subprocess
from itertools import chain
from pathlib import Path
from tempfile import TemporaryDirectory

from build_receipt import build_events, input_paths, source_identity, toolchain, workspace_inputs
from check import (DIRECTORY, PLAN_COMMANDS, PLAN_INVARIANTS, PLAN_RULES, ROOT, RUN_SCOPES, SHA256,
                   digest, exact_keys, read_ledger, require, source_bindings_identity, unique_object)
from execution import MAXIMUM_LOG_BYTES, execute, save
from performance.ingress import ingress_samples
from performance.paired_receipt import zero_rule_summary

WORKERS = {
    "config": ("contracts/config_check.py", "Configuration", RUN_SCOPES["config"]),
    "contracts": ("contracts/contracts_check.py", "Contract", RUN_SCOPES["contracts"]),
    "schema": ("contracts/schema_verify.py", "Schema", RUN_SCOPES["schema"]),
    "system": ("system/verify_foundation.py", "System", RUN_SCOPES["system"]),
    "performance": ("performance/verify.py", "Performance", "paired_dynamic_host"),
}
CASE_REGISTRIES = {
    "contracts": "contracts/contract-cases.json",
    "schema": "contracts/schema-cases.json",
}


COMMAND_TIMEOUT_SECONDS = 2500


def read_json(path):
    """Read bounded, unambiguous evidence JSON."""
    require(path.stat().st_size <= MAXIMUM_LOG_BYTES, f"Command evidence exceeds its size limit: {path}")
    return json.loads(path.read_bytes(), object_pairs_hook=unique_object)


def command_inputs(gate=None):
    """Include policy, fixtures and deployment inputs in the normal-command snapshot."""
    raw = subprocess.check_output([
        "git", "ls-files", "--cached", "--others", "--exclude-standard", "-z", "--",
        "ng-gateway-xtask/verification", "ng-gateway-xtask/semantic/tests", "ng-gateway-xtask/tests/fixtures",
        "ng-gateway-xtask/tests/command_receipt.py",
        "gateway.toml", "deploy/compose/*.yaml", "deploy/helm/ng-gateway", "deploy/docker/resources/gateway.toml",
        "deploy/linux/resources/gateway.toml", "deploy/homebrew/resources/gateway.toml",
        "deploy/homebrew/scripts/gateway_config.rb", "deploy/homebrew/Formula/ng-gateway.rb.tmpl",
    ], cwd=ROOT, timeout=30)
    files = {ROOT / os.fsdecode(name) for name in raw.split(b"\0") if name}
    required = input_paths() | {path for path in files if path.is_file() and path != DIRECTORY / "ledger.json"}
    if gate == "contracts":
        from contracts.page_contract_codegen import qualification_inputs

        required.update(qualification_inputs())
    return required


def worker_outcome(gate, output):
    """Read the worker identity emitted by the normal entry point itself."""
    script, label, _ = WORKERS[gate]
    require(output.stat().st_size <= MAXIMUM_LOG_BYTES, "Normal CLI output exceeds its size limit")
    lines = output.read_text().splitlines()
    prefix = f"{label} receipts: "
    require(len(lines) == 2 and lines[1].startswith(prefix), f"Missing normal {gate} worker output")
    path = Path(lines[1][len(prefix):])
    target = Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target").resolve()
    require(path.is_absolute() and (ROOT in path.parents or target in path.parents) and path.resolve() == path,
            f"Worker output is outside the current checkout and build target: {path}")
    terminal = json.loads(lines[0], object_pairs_hook=unique_object)
    argv = terminal["argv"]
    require(len(argv) == 5 and argv[1:] == ["-B", str(DIRECTORY / script), "--worker", str(path)],
            f"Worker output is from a different gate: {gate}")
    require(read_json(path / "terminal.json") == terminal, f"Worker terminal differs from normal {gate} output")
    return path, terminal


def worker_artifacts(directory, gate):
    """Bind every direct artifact and the contracts worker's independent compiler outputs."""
    entries = directory.iterdir()
    sorting = directory / "sort-ownership"
    if gate == "contracts":
        from contracts.contracts_check import OPCUA_COMPILE

        for folder in (sorting, directory / "schema-typescript", directory / OPCUA_COMPILE):
            if folder.resolve() == folder:
                entries = chain(entries, folder.rglob("*"))
    return {entry.relative_to(directory).as_posix(): digest(entry) for entry in sorted(entries)
            if entry.is_file() and entry.resolve() == entry and entry.stat().st_size <= MAXIMUM_LOG_BYTES}


def record(command, directory):
    """Run the exact Cargo command, retain separate streams and freeze its evidence."""
    require(command in PLAN_COMMANDS, f"Unknown P01 command: {command}")
    target = Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target").resolve()
    require(ROOT in directory.parents or target in directory.parents,
            "Current command output must be in its checkout or build target")
    directory.mkdir(parents=True)
    target.mkdir(parents=True, exist_ok=True)
    gate = command.split()[2]
    required = command_inputs(gate)
    before = workspace_inputs(directory / "inputs-before", required)
    compiler, bindings = toolchain(), source_bindings_identity()
    budget = COMMAND_TIMEOUT_SECONDS
    if gate == "performance":
        from performance.verify import measurement_timeout

        budget += measurement_timeout()
    terminal = execute(command.split(), directory, target, budget, separate_stderr=True)
    after = workspace_inputs(directory / "inputs-after", command_inputs(gate))
    if before != after or compiler != toolchain() or bindings != source_bindings_identity():
        terminal.update(state="INPUTS_CHANGED")
    source = directory / "workspace-inputs.json"
    save(source, {"phase": "P01", "source_scope": "workspace_rust_and_cargo",
                  "inputs_sha256": before, "source_sha256": source_identity(before), "toolchain": compiler,
                  "source_bindings_sha256": bindings})
    terminal["workspace_source_report_sha256"] = digest(source)
    if gate in WORKERS:
        try:
            path, _ = worker_outcome(gate, directory / "command.log")
            terminal["worker_artifacts"] = worker_artifacts(path, gate)
        except (KeyError, OSError, TypeError, ValueError) as error:
            terminal["report_error"] = str(error)
    save(directory / "terminal.json", terminal)
    print(f"{command} exited {terminal['exit_code']}: {directory}")
    return 0 if terminal["state"] == "PASSED" and "report_error" not in terminal else 1


def verify_architecture(report, strict):
    """Verify the normal Rust report after checking the command's source snapshot."""
    scope = "function_review_audit" if strict else "first_party_architecture"
    require(report["phase"] == "P01" and report["scope"] == scope and report["coverage"] == "complete",
            f"Incomplete command report: {scope}")
    require(SHA256.fullmatch(report["authored_source_sha256"])
            and report["source_failures"] == [] and report["missing_semantic_scopes"] == []
            and report["missing_full_coverage_proofs"] == [] and report["unqualified_rule_ids"] == []
            and report["rule_qualification_failures"] == {},
            f"Architecture report has failed or missing checks: {scope}")
    exact_keys(report["qualified_rule_ids"], PLAN_RULES, f"{scope} qualified rule fixtures")
    layout = report.get("module_layout")
    require(isinstance(layout, dict) and layout.get("coverage") == "complete"
            and layout.get("findings") == [] and layout.get("deferred") == []
            and layout.get("unreached_sources") == []
            and all(type(layout.get(key)) is int and layout[key] > 0
                    for key in ("target_roots", "source_files", "named_contexts", "declarations_resolved")),
            "Incomplete or noncompliant module layout report")
    protocols = report.get("protocol_boundaries")
    require(isinstance(protocols, dict) and protocols.get("status") == "checked"
            and isinstance(protocols.get("overview"), dict),
            "Missing or failed protocol boundary check")
    for field, minimum in (("public_paths", 1), ("test_layout", 0)):
        item = report.get(field)
        require(isinstance(item, dict) and item.get("status") == "checked"
                and type(item.get("count")) is int and item["count"] >= minimum,
                f"Missing or failed {field} check")
    if not strict:
        static = {rule for rule in PLAN_RULES if not rule.startswith("CT")} | {"CT004", "CT005"}
        rules = report["rules_inspected"]
        require(static <= set(rules) <= PLAN_RULES and len(rules) == len(set(rules))
                and report["files_scanned"] > 0 and not report["required_coverage"]
                and report["vendor_sources_pending"] == 0
                and all(finding["severity"] == "review" for finding in report["findings"]),
                "Architecture report omits rules or contains unresolved failures")
    else:
        require(report["require_reviewed"] is True and report["unreviewed"] == []
                and report["expired_function_names"] == [] and report["findings"] == [],
                "Strict audit has pending or expired reviews")
    families = report["family_reports"]
    exact_keys(families, {"AR", "RS", "FD", "CT"}, f"{scope} family reports")
    severities = ("hard", "review") if strict else ("hard",)
    for family, result in families.items():
        require(result["coverage"] == "complete"
                and all(type(result[producer][severity]) is int and result[producer][severity] == 0
                        for producer in ("authored_rows", "other_producer_rows") for severity in severities),
                f"{scope} lacks a complete {family} report")
        if strict:
            exact_keys(result["rules_inspected"], {rule for rule in PLAN_RULES if rule.startswith(family)},
                       f"strict audit {family} rules")


def verify_rust_cases(gate, report, output, events, target):
    """Replay execution proof for every exact case in the current registry."""
    from rust_cases import artifact_paths, select_packages, verify_case

    if gate == "system":
        from system.verify_foundation import invariant_registrations, registered_cases, selected_path_witnesses, verify_abi_layout

        registry = registered_cases()
    else:
        registry = read_json(DIRECTORY / CASE_REGISTRIES[gate])["cases"]
    required = {row["id"]: row for row in registry}
    require(required and len(required) == len(registry), f"Empty or repeated {gate} cases in registry")
    exact_keys((row["id"] for row in report["cases"]), required.keys(), f"{gate} case results")
    require(report["passed"] == len(required), f"Incomplete {gate} case execution")
    packages = select_packages(read_json(output("cargo-metadata.stdout")), registry)
    selected = artifact_paths(events, packages, target)
    executable_digests = {}
    for case in report["cases"]:
        case_id = case["id"]
        require(case["state"] == "PASSED" and all(case[key] == value for key, value in required[case_id].items()),
                f"Wrong or failed {gate} case: {case_id}")
        path = selected[(case["package"], case["target"])]
        require(str(path) == case["artifact"],
                f"{gate} case executable comes from a different Cargo target: {case_id}")
        if path not in executable_digests:
            executable_digests[path] = digest(path)
        require(executable_digests[path] == case["artifact_sha256"]
                and verify_case(output(f"case-{case_id}.stdout"), case["name"]),
                f"{gate} case lacks current execution evidence: {case_id}")
    if gate == "system":
        from architecture.retired_paths import compile_paths

        require(report["inv11_selected_path_witnesses"] == selected_path_witnesses(report["cases"]),
                "System report differs from the same-run public path parser witnesses")
        require(not report["invariants_outside_registry"], "System report omits Phase-01 invariants")
        require(invariant_registrations(registry) == PLAN_INVARIANTS,
                "System case registry does not cover every Phase-01 invariant")
        require(report.get("retired_paths") == compile_paths(events, target),
                "System report differs from the current Release external compiler outcomes")
        with TemporaryDirectory(prefix="sdk-abi-", dir=target) as directory:
            require(report.get("native_abi_layout") == verify_abi_layout(events, Path(directory)),
                    "System report differs from the executed current Release C and Rust layouts")
    if gate == "contracts":
        from contracts.contracts_check import OPCUA_COMPILE, opcua_compile_evidence, opcua_release_units
        from contracts.sort_ownership import verify_report

        sorting = report.get("sort_ownership")
        require(sorting, "Contracts lack independent sorting compiler evidence")
        verify_report(sorting, output, events, target)
        verify_contract_obligations(report["case_obligations"])
        verify_contract_codegen(report, output)
        opcua = output(f"{OPCUA_COMPILE}/report.json")
        expected = opcua_compile_evidence(
            opcua.parent, lambda name: output(f"{OPCUA_COMPILE}/{name}"), events,
            opcua_release_units(events, target), report["inputs_sha256"],
        )
        require(report["opcua_macro_compile"] == read_json(opcua) == expected,
                "Contracts lack the same-run OPC UA macro compile evidence")


def verify_contract_obligations(observed):
    """Require each wire rule's exact registered evidence assignment."""
    from contracts.contracts_check import CONTRACT_CASE_OBLIGATIONS

    require(isinstance(observed, dict), "Invalid contract obligations map")
    exact_keys(observed, set(CONTRACT_CASE_OBLIGATIONS), "contract obligations")
    for rule, expected in CONTRACT_CASE_OBLIGATIONS.items():
        cases = observed[rule]
        require(isinstance(cases, list) and all(isinstance(case, str) for case in cases),
                f"Invalid case list for contract obligation {rule}")
        exact_keys(cases, set(expected), f"{rule} contract obligation cases")


def verify_contract_codegen(report, output):
    """Replay directional roots, tool stages and generated UI declaration evidence."""
    from contracts.contracts_check import REQUIRED_DIRECTIONAL_ROOTS
    from contracts.page_contract_codegen import (CONTRACTS, LOCKED_TOOL, RESOURCES, UI_WORKSPACE,
                                      consumer_command, declaration_directory, declaration_names,
                                      generate_command, qualification_inputs, root_coordinates,
                                      schema_output_names)
    from rust_cases import verify_case

    path = output("schema-typescript/report.json")
    generated = read_json(path)
    summary = report["schema_codegen"]
    require(summary == {"state": "PASSED", "roots": list(RESOURCES), "report_sha256": digest(path)}
            and generated["state"] == "PASSED" and generated["roots"] == list(RESOURCES)
            and REQUIRED_DIRECTIONAL_ROOTS <= set(generated["roots"])
            and generated["profile"] == "release" and len(generated["cases"]) == len(RESOURCES),
            "Incomplete directional Schema and TypeScript evidence")
    expected_paths = {file.relative_to(ROOT).as_posix() for file in qualification_inputs()}
    inputs = generated["inputs_sha256"]
    exact_keys(inputs, expected_paths, "directional contract inputs")
    require(all(report["inputs_sha256"].get(path) == sha for path, sha in inputs.items()),
            "Directional Schema and TypeScript used different inputs")

    def stage(base):
        terminal = read_json(output(base + ".json"))
        require(terminal["state"] == "PASSED" and type(terminal["exit_code"]) is int
                and terminal["exit_code"] == 0, f"Directional contract stage failed: {base}")
        for suffix in (".stdout", ".stderr"):
            log = output(base + suffix)
            require(digest(log) == terminal["logs_sha256"].get(log.name),
                    f"Directional contract diagnostics changed: {base}")
        return terminal

    tool = stage("schema-typescript/tool-install")
    pnpm = ["corepack", read_json(LOCKED_TOOL / "package.json")["packageManager"]]
    tool_root = Path(tool["cwd"])
    require(tool_root.parent == path.parent and tool_root.name.startswith("tool-")
            and tool["argv"] == [*pnpm, "install", "--frozen-lockfile", "--ignore-scripts"],
            "Directional contract did not install the pinned toolchain")
    actual_cases = {case["id"]: case for case in report["cases"]}
    verified_outputs = {}

    for resource, observed in zip(RESOURCES, generated["cases"], strict=True):
        case_id, name, variable, prefix = root_coordinates(resource)
        case = actual_cases[case_id]
        require(observed == {"resource": resource, "id": case_id, "name": name,
                             "artifact": case["artifact"], "artifact_sha256": case["artifact_sha256"],
                             "schema_output_variable": variable},
                f"Directional contract used another Rust case: {resource}")
        relative = f"schema-typescript/{resource}"
        output_root = path.parent / resource
        rust = stage(relative + "/rust")
        require(rust["argv"] == ["env", f"{variable}={output_root / 'schema'}", case["artifact"],
                                  name, "--exact", "--test-threads=1"]
                and rust["cwd"] == str(CONTRACTS) and verify_case(output(relative + "/rust.stdout"), name),
                f"Directional contract did not execute its exact Rust case: {resource}")
        node = stage(relative + "/generator")
        tsc = stage(relative + "/consumer")
        require(node["argv"] == generate_command(tool_root, resource, output_root)
                and node["cwd"] == str(UI_WORKSPACE)
                and tsc["argv"] == consumer_command(pnpm, prefix) and tsc["cwd"] == str(tool_root),
                f"Directional contract did not execute the expected generator and consumer: {resource}")
        for name in schema_output_names(resource):
            path_in_scope = f"{resource}/schema/{name}"
            verified_outputs[path_in_scope] = digest(output(f"schema-typescript/{path_in_scope}"))
        ui_declarations = declaration_directory(prefix)
        for name in declaration_names(prefix):
            path_in_scope = f"{resource}/typescript/{name}"
            published = output(f"schema-typescript/{path_in_scope}")
            verified_outputs[path_in_scope] = digest(published)
            require(published.read_bytes() == (ui_declarations / name).read_bytes(),
                    f"Directional declaration differs from its UI consumer: {name}")
    require(verified_outputs == generated["outputs_sha256"], "Directional contract outputs changed")


def verify_configuration(report, output, events, target):
    """Require the real startup test matrix and all deployment renderers."""
    from contracts.config_check import COMPOSE, PACKAGE, TESTS, configuration_executables

    exact_keys(report["tests"], TESTS, "configuration tests")
    exact_keys((row["file"] for row in report["compose"]), set(COMPOSE), "Compose templates")
    exact_keys((row["runtime_overrides"] for row in report["helm"]), {True, False}, "Helm modes")
    executables = report["executables_sha256"]
    products = Path(report["build"]["artifact_target"])
    for name, path in configuration_executables(events, ROOT / PACKAGE / "Cargo.toml", target, products).items():
        require(executables.get(str(path)) == digest(path),
                f"Configuration executable differs from its current Release build: {name}")
    raw = output("config-tests.stdout").read_text().splitlines()
    require(all(raw.count(f"test {name} ... ok") == 1 for name in TESTS)
            and sum(line.startswith(f"test result: ok. {len(TESTS)} passed; 0 failed; 0 ignored;")
                    for line in raw) == 1,
            "Configuration report lacks the exact startup test execution")


def performance_rows(report, output, source_sha256, baseline_sha256, contract):
    """Resolve the comparison without qualifying any workload by its label."""
    comparisons = read_json(output("paired-measurements.json"))
    require(comparisons["candidate_source_sha256"] == source_sha256
            and SHA256.fullmatch(baseline_sha256) and baseline_sha256 != source_sha256
            and comparisons["baseline_source_sha256"] == baseline_sha256
            and comparisons["profile"] == "release" and report["profile"] == "release",
            "Performance comparison lacks the frozen baseline and current Release source identities")
    rows = comparisons["workloads"]
    exact_keys(rows, contract["workloads"].keys(), "performance workloads")
    return rows


def compact_performance(report, *, round_projection=None):
    """Keep comparisons and terminal states while verifying the raw data in the current run."""
    if report is None:
        return None
    compact = dict(report)
    for name in ("scales", "observations"):
        if name in report:
            compact[name] = [compact_performance(row, round_projection=round_projection) for row in report[name]]
    for field in ("pairs", "candidate_rounds"):
        if field not in report:
            continue
        compact[field] = []
        for sample in report[field]:
            row = dict(sample)
            for name in ("results", "measured"):
                if name in row:
                    row[name] = {role: round_projection(outcome) if round_projection else
                                 {key: outcome[key] for key in ("state", "exit_code", "detail") if key in outcome}
                                 for role, outcome in row[name].items()}
            compact[field].append(row)
    return compact


def verify_zero_rule_observations(report, output, contract, pairs):
    """Recompute the established zero-rule ingress and throughput decision."""
    seen_traces = set()
    zero_rules = {"baseline": [], "candidate": []}
    require(len(pairs) >= contract["comparison"]["minimum_pairs"]
            and len({pair["pair"] for pair in pairs}) == len(pairs),
            "Too few independent zero-rule comparison pairs")
    for pair in pairs:
        for side in ("baseline", "candidate"):
            measurement = pair[side]
            identity = f"zero_rules/{pair['pair']}/{side}"
            trace = measurement.get("trace")
            require(isinstance(trace, str) and Path(trace).name == trace and Path(trace).suffix == ".tsv",
                    f"Missing raw ingress observation: {identity}")
            path = output(trace)
            sha = digest(path)
            require(sha not in seen_traces, f"Reused raw ingress observation: {identity}")
            seen_traces.add(sha)
            actual = ingress_samples(path, contract["observation"])
            expected = {"accepted": actual["accepted"], "duration_ns": actual["duration_ns"],
                        "ingress_p99_ns": actual["p99_ns"]}
            require(all(type(measurement.get(field)) is int and measurement[field] == value
                        for field, value in expected.items()), f"Ingress summary differs from raw data: {identity}")
            require(actual["failed"] == 0 and actual["p99_ns"] > 0,
                    f"Zero-rule ingress observation contains failures or no measurable p99: {identity}")
            zero_rules[side].append(actual)
    summary, _, _ = zero_rule_summary(zero_rules, contract["comparison"])
    require(json.dumps(report.get("zero_rules"), sort_keys=True) == json.dumps(summary, sort_keys=True),
            "Final zero-rule decision differs from its verified raw observations")


def verify_performance(report, output, source_sha256, baseline_sha256, sources):
    """Require each workload's actual raw schema, then recompute the final comparison."""
    from performance import collection_prepare
    from performance import observe_delivery
    from performance import observe_dirty
    from performance import observe_mapped_json
    from performance import observe_monitor
    from performance import observe_native_abi
    from performance import observe_snapshot
    from performance import observe_zero_rules

    contract = read_json(DIRECTORY / "performance/workloads.json")
    rows = performance_rows(report, output, source_sha256, baseline_sha256, contract)
    receipts = {
        observe_zero_rules.SCOPE: observe_zero_rules.RECEIPT,
        collection_prepare.SCOPE: collection_prepare.LOCAL_RECEIPT,
        observe_mapped_json.SCOPE: observe_mapped_json.RECEIPT,
        observe_monitor.SCOPE: observe_monitor.RECEIPT,
        observe_snapshot.SCOPE: observe_snapshot.RECEIPT,
        observe_native_abi.SCOPE: observe_native_abi.RECEIPT,
        **dict.fromkeys(observe_delivery.SCOPES, observe_delivery.RECEIPT),
        **dict.fromkeys(observe_dirty.SCOPES, observe_dirty.RECEIPT),
    }
    require(set(rows) == set(receipts), "The raw performance readers do not cover the registered workloads")
    for scope, receipt in receipts.items():
        require(rows[scope] == {"receipt": receipt}, f"{scope} is missing its dedicated original receipt")
    zero = observe_zero_rules.verify_zero_rules(output(observe_zero_rules.RECEIPT), contract, sources)
    require(zero["complete"] and report.get("live_zero_rules") == compact_performance(zero),
            "Zero-rule comparison differs from its original scaled Modbus observations")
    preparation = collection_prepare.verify_preparation_pairs(
        output(collection_prepare.LOCAL_RECEIPT), contract, sources=sources, full=True)
    require(preparation["complete"] and report.get(collection_prepare.SCOPE) == compact_performance(preparation),
            "Collection preparation summary differs from its actual raw observations")
    mapping = observe_mapped_json.verify_mapping(output(observe_mapped_json.RECEIPT), contract, sources)
    require(mapping["complete"] and report.get(observe_mapped_json.SCOPE) == compact_performance(mapping),
            "Mapped JSON summary differs from its actual raw observations")
    delivery = observe_delivery.verify_delivery(output(observe_delivery.RECEIPT), contract, sources)
    require(delivery["complete"] and report.get("delivery") == compact_performance(delivery),
            "Delivery summary differs from its actual raw observations")
    monitor = observe_monitor.verify_monitor(output(observe_monitor.RECEIPT), contract, sources)
    require(monitor["complete"] and report.get(observe_monitor.SCOPE) == compact_performance(monitor),
            "Monitor summary differs from its original encoded bodies and client acknowledgements")
    snapshot = observe_snapshot.verify_snapshot(output(observe_snapshot.RECEIPT), contract, sources)
    require(snapshot["complete"] and report.get(observe_snapshot.SCOPE) == compact_performance(snapshot),
            "Snapshot summary differs from its original publication and retained reader observations")
    native_abi = observe_native_abi.verify_native_abi(output(observe_native_abi.RECEIPT), contract, sources)
    require(native_abi["complete"] and report.get(observe_native_abi.SCOPE) == compact_performance(native_abi),
            "Native ABI summary differs from its original collection and retirement observations")
    dirty = observe_dirty.verify_dirty_pairs(output(observe_dirty.RECEIPT), contract, sources)
    require(dirty["complete"] and report.get("dirty") == compact_performance(dirty),
            "The dirty summary differs from its original changed values, work scans and broker acknowledgements")


def verify_worker(gate, terminal, log, manifest):
    """Match the public command to the worker report it actually emitted."""
    directory, worker = worker_outcome(gate, log)
    target = Path(terminal["target"])
    require(worker["state"] == "PASSED" and type(worker["exit_code"]) is int and worker["exit_code"] == 0
            and worker["cwd"] == terminal["cwd"] and worker["target"] == str(target),
            f"Normal {gate} command lacks a successful same-target worker")
    files = terminal["worker_artifacts"]

    def output(name):
        path = directory / name
        require(directory in path.parents and path.is_file() and path.resolve() == path
                and files.get(name) and digest(path) == files[name],
                f"Missing or changed {gate} worker evidence: {name}")
        return path

    require(output("command.log") == Path(worker["log"]["path"])
            and files["command.log"] == worker["log"]["sha256"], f"Wrong {gate} worker log")
    report = read_json(output("report.json"))
    require(report["phase"] == "P01" and report.get("coverage") == "complete"
            and report["scope"] == WORKERS[gate][2] and not report.get("remaining"),
            f"Incomplete command report: {gate}")
    observed, expected = report["inputs_sha256"], manifest["inputs_sha256"]
    require({"Cargo.lock", "Cargo.toml", "rust-toolchain.toml"} <= observed.keys()
            and all(name in expected and expected[name] == sha for name, sha in observed.items()),
            f"{gate} report uses different source inputs")
    if gate == "performance":
        verify_performance(report, output, manifest["source_sha256"], read_ledger()["base"]["freeze_sha256"],
                           manifest["inputs_sha256"])
        return
    require(not report["missing_source_scenarios"], f"{gate} report omits required source scenarios")
    events = output("cargo-artifacts.stdout")
    build = report["build"]
    require(build["profile"] == "release" and build["cargo_lock_sha256"] == expected["Cargo.lock"]
            and build["toolchain"] == manifest["toolchain"] and build["cargo_events_sha256"] == files[events.name]
            and build["source_bindings_sha256"] == manifest["source_bindings_sha256"],
            f"{gate} report uses a different Release build")
    if gate == "config":
        verify_configuration(report, output, build_events(events), target)
    else:
        verify_rust_cases(gate, report, output, events, target)


def verify_command(command, terminal, log, source):
    """Verify a command-specific proof independently of scoped work-item sign-off."""
    tokens = command.split()
    ci = ["cargo", "run", "--locked", "-p", "ng-gateway-xtask", "--", *tokens[2:]]
    require(terminal.get("argv") in (tokens, ci) and terminal.get("cwd") == str(ROOT),
            f"Final command terminal is not the normal CLI: {command}")
    require(type(terminal["exit_code"]) is int and terminal["exit_code"] == 0
            and not any(terminal[key] for key in ("environment_stop", "external_signal", "runner_error",
                                                  "unretired_group_members_after_leader_exit"))
            and "report_error" not in terminal, f"Final command did not finish successfully: {command}")
    require(source.parent == log.parent and terminal.get("workspace_source_report_sha256") == digest(source),
            f"Final command lacks its same-run source snapshot: {command}")
    require(terminal.get("state") == "PASSED", f"Final command did not retain current successful inputs: {command}")
    diagnostics = Path(terminal["stderr"]["path"])
    require(diagnostics == log.with_suffix(".stderr") and diagnostics.resolve() == diagnostics
            and digest(diagnostics) == terminal["stderr"]["sha256"],
            f"Final command diagnostics are missing or changed: {command}")
    manifest = read_json(source)
    inputs = manifest["inputs_sha256"]
    require({path.relative_to(ROOT).as_posix() for path in command_inputs(tokens[2])} <= inputs.keys()
            and manifest["source_sha256"] == source_identity(inputs) and manifest["toolchain"] == toolchain()
            and manifest["source_bindings_sha256"] == source_bindings_identity(),
            f"Final command has expired source, policy or toolchain inputs: {command}")
    if tokens[2] == "architecture":
        verify_architecture(read_json(log), strict=tokens[3] == "audit-functions")
    else:
        verify_worker(tokens[2], terminal, log, manifest)
