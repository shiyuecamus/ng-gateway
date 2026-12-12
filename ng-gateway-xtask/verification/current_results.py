"""Capture and verify a single current Phase-01 result summary."""

from contextlib import nullcontext
from datetime import UTC, datetime
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from tempfile import NamedTemporaryFile, TemporaryDirectory, mkdtemp

from build_receipt import (SCOPED_BUILD_TIMEOUT_SECONDS, BuildReceipt, build_events, input_paths, prepare,
                           source_identity, toolchain, workspace_inputs)
from architecture.capture_native_test_macros import (
    EVIDENCE_ENV as TEST_MACROS_ENV,
    PIN_ENV as TOKIO_PIN_ENV,
    capture_for_release,
)
from architecture.capture_semantic import ANALYSIS_TIMEOUT_SECONDS, FIXTURE_TIMEOUT_SECONDS
from check import (COMMANDS_BY_GATE, DIRECTORY, PLAN_COMMANDS, PLAN_INVARIANTS, PLAN_RULES, PLAN_SOURCE_ITEMS, ROOT, SHA256,
                   digest, exact_keys, read_ledger, require, source_bindings_identity, unique_object)
from command_receipt import COMMAND_TIMEOUT_SECONDS, command_inputs, read_json, record, verify_command, worker_outcome
from execution import CONTRACT_RULES_ENV, RECEIPT_ENV, WORKER_ROOT_ENV, execute
import legal_cargo
from architecture.native_test_cases import CATALOGUE_ENV as NATIVE_TESTS_ENV, capture as capture_native_cases
from source_policy import OBLIGATIONS
from performance.snapshot_checkout import checkout_digest

SEMANTIC_ENV = "NG_GATEWAY_SEMANTIC_EVIDENCE"
TEST_LAYOUT_ENV = "NG_GATEWAY_P01_TEST_LAYOUT_EVIDENCE"
TEST_RESULT = re.compile(rb"^test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored;")


def target():
    return Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target").resolve()


def summary_path():
    return target() / "phase-01" / "current-results.json"


def read(path):
    return json.loads(path.read_bytes(), object_pairs_hook=unique_object)


def ui_checkout():
    """Describe the Gitlink and the actual UI checkout used during this run."""
    directory = ROOT / "ng-gateway-ui"
    expected = subprocess.check_output(["git", "rev-parse", "HEAD:ng-gateway-ui"], cwd=ROOT,
                                       text=True, timeout=15).strip()
    try:
        path = subprocess.check_output(["git", "rev-parse", "--show-toplevel"], cwd=directory,
                                       text=True, timeout=15).strip()
        require(Path(path).resolve(strict=True) == directory, "The UI submodule is not initialized")
        actual = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=directory,
                                        text=True, timeout=15).strip()
        status = subprocess.check_output(["git", "status", "--porcelain=v1", "--untracked-files=all"],
                                         cwd=directory, timeout=30)
        return {"gitlink": expected, "head": actual, "clean": not status,
                "source_sha256": checkout_digest(directory, ui=True)}
    except (OSError, ValueError, subprocess.SubprocessError):
        return {"gitlink": expected, "head": None, "clean": False}


def identity(scratch, name):
    inputs = workspace_inputs(scratch / name, input_paths())
    verification = {path.relative_to(ROOT).as_posix(): digest(path) for path in command_inputs("contracts")
                    if path.relative_to(ROOT).as_posix() not in inputs}
    decisions = json.dumps(read_ledger()["decisions"], sort_keys=True, separators=(",", ":")).encode()
    verification["ledger.json#decisions"] = sha256(decisions).hexdigest()
    return {"source_sha256": source_identity(inputs), "toolchain": toolchain(),
            "source_bindings_sha256": source_bindings_identity(),
            "verification_inputs_sha256": source_identity(verification), "ui_checkout": ui_checkout()}, inputs


def source_claims(gate):
    return {identity: gates[gate] for identity, (_, _, _, gates) in OBLIGATIONS.items() if gate in gates}


def completed_claims(command, report):
    """Read the actual coverage already validated by the normal command verifier."""
    gate = command.split()[2]
    expected = source_claims(gate)
    if gate != "architecture":
        sources = report["source_items"]
        exact_keys((item["id"] for item in sources), expected.keys(), f"{gate} source items")
        for item in sources:
            scenarios = item["scenarios"]
            require([scenario["scenario"] for scenario in scenarios] == list(expected[item["id"]])
                    and all(scenario["state"] == "PASSED" for scenario in scenarios),
                    f"{gate} source {item['id']} lacks its current cases")
    rules = []
    if command == COMMANDS_BY_GATE["audit"]:
        rules = [rule for family in report["family_reports"].values() for rule in family["rules_inspected"]]
    invariants = sorted({case["invariant"] for case in report["cases"] if "invariant" in case}) if gate == "system" else []
    return {"sources": sorted(expected), "rules": sorted(rules), "invariants": invariants}


def unresolved(report):
    """Keep the identifiers needed to resolve an incomplete scope."""
    remaining = {key: report[key] for key in ("remaining", "missing_full_coverage_proofs",
                 "missing_semantic_scopes", "missing_source_scenarios", "invariants_outside_registry",
                 "publication_remaining", "native_abi_remaining", "retired_paths_remaining",
                 "unqualified_rule_ids", "rule_qualification_failures")
                 if report.get(key)}
    failures = [f"{case['id']} ({case['state']})" for case in report.get("cases", [])
                if case["state"] != "PASSED"]
    if failures:
        remaining["cases"] = failures
    if "family_reports" in report:
        remaining["architecture_findings"] = {
            family: {
                severity: sum(counts[producer][severity] for producer in ("authored_rows", "other_producer_rows"))
                for severity in ("hard", "review")
            }
            for family, counts in report["family_reports"].items()
        }
        remaining["function_name_reviews"] = report["selected_function_name_reviews"]
        native = report["native_reviews"]
        remaining["native_reviews"] = {"accepted": len(native["accepted"]), "rejected": len(native["rejected"]),
                                       "unreviewed_sites": native["unreviewed_sites"]}
    return remaining


def summarize(command, output, common):
    record(command, output)
    terminal, stdout, manifest = (output / name for name in ("terminal.json", "command.log", "workspace-inputs.json"))
    outer, snapshot = read(terminal), read(manifest)
    require(all(snapshot["inputs_sha256"].get(name) == sha for name, sha in common.items()),
            f"The command used another checkout snapshot: {command}")
    gate = command.split()[2]
    observed = {"command": command, "exit_code": outer["exit_code"], "state": outer["state"],
                "worker_exit": None, "coverage": "incomplete", "report_sha256": None}
    try:
        report = stdout
        payload = None
        if gate != "architecture":
            worker, result = worker_outcome(gate, stdout)
            report = worker / "report.json"
            observed["worker_exit"] = result["exit_code"]
        if report.is_file() and report.stat().st_size:
            observed["report_sha256"] = digest(report)
            payload = read_json(report)
            observed["scope"] = payload["scope"]
            observed["unresolved"] = (
                unresolved(payload) if outer["exit_code"] != 0 or payload["coverage"] != "complete" else {}
            )
            if gate == "architecture":
                families = payload["family_reports"]
                observed["rule_reviews"] = {
                    rule: {**families[rule[:2]]["rules"][rule],
                           "cases_qualified": rule in payload["qualified_rule_ids"]}
                    for rule in ("FD001", "FD004", "FD005", "RS007")
                }
            if "cases" in payload:
                observed["cases"] = {"passed": payload["passed"], "registered": len(payload["cases"])}
            if gate == "system":
                for field in ("native_abi_layout", "publication"):
                    if field in payload:
                        observed[field] = payload[field]
            if gate == "performance" and (mapping := payload.get("mapped_json")) is not None:
                observed["mapped_json"] = {
                    "source_sha256": mapping["source_sha256"],
                    "complete": mapping["complete"],
                    "scales": [{key: scope[key] for key in ("points", "thermally_matched_pairs",
                                                           "throughput_ratio", "complete")}
                               for scope in mapping["scales"]],
                }
            if gate == "performance" and (delivery := payload.get("delivery")) is not None:
                observed["delivery"] = {
                    "source_sha256": delivery["source_sha256"],
                    "complete": delivery["complete"],
                    "scales": [{key: scope[key] for key in ("scope", "destinations", "thermally_matched_pairs",
                                                           "throughput_ratio", "slow_throughput_ratio", "complete")
                                if key in scope} for scope in delivery["observations"]],
                }
            if gate == "performance" and (monitor := payload.get("websocket")) is not None:
                observed["websocket"] = {
                    "source_sha256": monitor["source_sha256"],
                    "complete": monitor["complete"],
                    "scales": [{key: row[key] for key in ("subscribers", "thermally_matched_pairs",
                                                         "throughput_ratio", "complete")}
                               for row in monitor["scales"]],
                }
            if gate == "performance" and (dirty := payload.get("dirty")) is not None:
                fields = ("scope", "points", "changed", "thermally_matched_pairs", "throughput_ratio",
                          "confirmed_throughput_ratio", "complete")
                limited_fields = ("baseline_status", "successful_candidate_rounds", "candidate_medians",
                                  "original_valid_pairs", "original_failure", "original_failed_rounds",
                                  "original_pair_subset")
                scales = []
                for row in dirty["observations"]:
                    scaled = {key: row[key] for key in fields}
                    if "mqtt_confirmation_policy" in row:
                        scaled["mqtt_confirmation_policy"] = row["mqtt_confirmation_policy"]
                    if row.get("baseline_status") == "limited":
                        scaled.update({key: row[key] for key in limited_fields if key in row})
                    scales.append(scaled)
                observed["dirty"] = {
                    "source_sha256": dirty["source_sha256"],
                    "complete": dirty["complete"],
                    "scales": scales,
                }
                if "retained_fixed_sampling" in dirty:
                    observed["dirty"]["retained_fixed_sampling"] = dirty["retained_fixed_sampling"]
                    observed["dirty"]["retained_fixed_products"] = dirty["retained_fixed_products"]
            if gate == "performance":
                for name in ("snapshot", "native_abi"):
                    if (measurement := payload.get(name)) is not None:
                        observed[name] = {
                            key: measurement[key] for key in ("source_sha256", "thermally_matched_pairs",
                                                               "throughput_ratio", "complete")
                        }
        if outer["exit_code"] == 0:
            verify_command(command, outer, stdout, manifest)
            require(payload is not None, f"Missing {gate} command report")
            observed["claims"] = completed_claims(command, payload)
            observed["coverage"] = "complete"
    except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as failure:
        observed["detail"] = str(failure).replace(str(ROOT) + "/", "")
        if outer["exit_code"] == 0:
            observed["state"] = "UNVERIFIED"
    return observed


def save_current(output, result):
    encoded = json.dumps(result, ensure_ascii=False, indent=2) + "\n"
    with NamedTemporaryFile(mode="w", dir=output.parent, delete=False) as stream:
        temporary = Path(stream.name)
        try:
            stream.write(encoded)
            stream.close()
            temporary.replace(output)
        finally:
            temporary.unlink(missing_ok=True)
    return result


def test_totals(release):
    """Preserve the actual libtest totals from the shared Release without its stdout."""
    terminal = read(release / "workspace-tests.json")
    suites = passed = failed = ignored = 0
    failed_cases = set()
    with (release / "cargo-test.stdout").open("rb") as stream:
        stream.seek(terminal["test_stdout_start_bytes"])
        for line in stream:
            if outcome := TEST_RESULT.match(line):
                successes, failures, skips = map(int, outcome.groups())
                suites += 1
                passed += successes
                failed += failures
                ignored += skips
            if line.startswith(b"test ") and line.rstrip().endswith(b" ... FAILED"):
                failed_cases.add(line.rstrip().removeprefix(b"test ").removesuffix(b" ... FAILED").decode())
    totals = {"suites": suites, "passed": passed, "failed": failed, "ignored": ignored}
    if failed_cases:
        totals["failed_cases"] = sorted(failed_cases)
    return totals


def capture_semantics(scratch, target_dir):
    """Run the existing scoped analyzer with this run's inputs and ephemeral output."""
    if ROOT not in scratch.parents:
        return {"state": "NOT_RUN", "detail": "The semantic analyzer requires the standard in-workspace target"}
    executable = target_dir / "debug" / "ng-gateway-semantic"
    manifest = ROOT / "ng-gateway-xtask/semantic/Cargo.toml"
    compilation = scratch / "semantic-tool"
    compilation.mkdir()
    terminal = execute(["cargo", "build", "--locked", "--manifest-path", str(manifest),
                        "--message-format=json-render-diagnostics"], compilation, target_dir,
                       SCOPED_BUILD_TIMEOUT_SECONDS, separate_stderr=True)
    if terminal["state"] != "PASSED":
        return {"state": terminal["state"], "exit_code": terminal["exit_code"],
                "detail": f"The locked semantic analyzer build ended {terminal['state']}"}
    try:
        cargo_log = compilation / "command.log"
        tools = [event for event in build_events(cargo_log) if event["reason"] == "compiler-artifact"
                 and event["manifest_path"] == str(manifest) and event["executable"] == str(executable)
                 and event["target"]["kind"] == ["bin"] and event["target"]["name"] == executable.name
                 and not event["profile"]["test"]]
        require(len(tools) == 1 and executable.is_file() and executable.resolve(strict=True) == executable,
                "Cargo did not select the current semantic executable")
    except (KeyError, OSError, TypeError, ValueError) as failure:
        return {"state": "UNVERIFIED", "detail": str(failure).replace(str(scratch) + "/", "")}
    output = scratch / "compiled-scopes"
    output.mkdir()
    args = [sys.executable, "-B", str(DIRECTORY / "architecture/capture_semantic.py"), str(executable),
            str(DIRECTORY / "architecture/semantic-queries.json"), str(output), "--qualify-rules"]
    terminal = execute(args, output, target_dir, ANALYSIS_TIMEOUT_SECONDS + FIXTURE_TIMEOUT_SECONDS + 100,
                       separate_stderr=True)
    if terminal["state"] != "PASSED":
        diagnostics = (output / "command.stderr").read_text(errors="replace").strip().splitlines()
        return {"state": terminal["state"], "exit_code": terminal["exit_code"],
                "detail": diagnostics[-1].replace(str(scratch) + "/", "") if diagnostics else terminal["runner_error"]}
    os.environ[SEMANTIC_ENV] = str(output)
    qualification = read(output / "rule-qualification-terminal.json")
    callers = read(output / "function-callers.json")["report"]["files"]
    return {"state": "PASSED", "exit_code": 0, "inference_sha256": digest(output / "inference.json"),
            "cargo_events_sha256": digest(cargo_log),
            "reviewed_call_sites": sum(len(file["results"]) for file in callers),
            "fixture_qualification_exit": qualification["exit_code"]}


def capture_test_macros(scratch, target_dir, build, catalogue):
    """Bind the test-only macro expansions to the exact cases already run in this Release."""
    inventory = scratch / "native-macro-inventory"
    inventory.mkdir()
    # The syntax inventory does not need to replay semantic or behavioral witnesses.
    env = os.environ.copy()
    for key in (SEMANTIC_ENV, NATIVE_TESTS_ENV, TEST_MACROS_ENV, TOKIO_PIN_ENV):
        env.pop(key, None)
    terminal = execute(COMMANDS_BY_GATE["architecture"].split(), inventory, target_dir, COMMAND_TIMEOUT_SECONDS,
                       separate_stderr=True, environment=env)
    require(terminal["exit_code"] in (0, 1) and terminal["state"] in {"PASSED", "FAILED"},
            "The native macro inventory command did not finish")
    inventory_report = read(inventory / "command.log")
    require(inventory_report["phase"] == "P01" and inventory_report["scope"] == "first_party_architecture",
            "The native macro inventory belongs to a different command")
    evidence = capture_for_release(tool=target_dir / "debug" / "ng-gateway-semantic",
                                   build=build, architecture=inventory_report, catalogue=catalogue,
                                   output=scratch / "native-test-macros")
    require(TEST_MACROS_ENV in evidence and evidence.keys() <= {TEST_MACROS_ENV, TOKIO_PIN_ENV},
            "The test macro collector did not provide its current compiler evidence")
    envelope = read(ROOT / evidence[TEST_MACROS_ENV])
    request = read(ROOT / envelope["request"]["path"])
    os.environ.update(evidence)
    return {"state": "PASSED", "files": len(request["files"]),
            "macro_calls": sum(query["kind"] == "expand_macro" for file in request["files"]
                               for query in file["queries"]),
            "behavior_cases": len(envelope["behavior"]),
            "evidence_sha256": digest(ROOT / evidence[TEST_MACROS_ENV])}


def capture_test_layout(scratch, target_dir):
    """Collect the registered generated layouts under the actual Release test cfg."""
    executable = target_dir / "debug" / "ng-gateway-semantic"
    if not executable.is_file() or ROOT not in scratch.parents:
        return {"state": "NOT_RUN", "detail": "The current in-workspace semantic analyzer build is missing"}
    output = scratch / "compiled-test-layout"
    output.mkdir()
    args = [sys.executable, "-B", str(DIRECTORY / "architecture/capture_semantic.py"), str(executable),
            str(DIRECTORY / "architecture/test-layout-queries.json"), str(output), "--test-layout"]
    terminal = execute(args, output, target_dir, ANALYSIS_TIMEOUT_SECONDS + 120, separate_stderr=True)
    if terminal["state"] != "PASSED":
        detail = (output / "command.stderr").read_text(errors="replace").strip().splitlines()
        return {"state": terminal["state"], "exit_code": terminal["exit_code"],
                "detail": detail[-1].replace(str(scratch) + "/", "") if detail else terminal["runner_error"]}
    files = read(output / "layout-in-tests.json")["report"]["files"]
    roots = read(output / "module-layout-tests.json")["report"]["files"]
    os.environ[TEST_LAYOUT_ENV] = str(output)
    return {"state": "PASSED", "exit_code": 0, "files": len(files),
            "cargo_test_roots": len(roots),
            "macro_sites": sum(len(row["results"]) - 1 for row in files),
            "inference_sha256": digest(output / "inference.json")}


def quality_checks(directory, target_dir, build):
    """Read formatting, embedded UI and the registered UI-check terminals."""
    directory.mkdir()
    external = build.get("external_inputs", {})
    tree, store = external.get("ui_tree"), external.get("ui_store")
    checks = {"fmt": ["cargo", "fmt", "--all", "--", "--check"]}
    if SHA256.fullmatch(tree or "") and store:
        ui_root = ROOT / "ng-gateway-ui"
        ui = ui_root / "apps/web-antd"
        checks.update({
            "ui_artifact": ["cargo", "xtask", "verify-ui", "--dir", store],
            "ui_lint": ["pnpm", "--dir", str(ui_root), "run", "lint"],
            "ui_unit": ["pnpm", "--dir", str(ui_root), "exec", "vitest", "run", "--dom", "--reporter=json"],
            "ui_typecheck": ["pnpm", "--dir", str(ui), "run", "typecheck"],
            "ui_e2e_typecheck": ["pnpm", "--dir", str(ui), "run", "typecheck:e2e"],
        })
    observations = {}
    for name, command in checks.items():
        work = directory / name
        work.mkdir()
        outcome = execute(command, work, target_dir, SCOPED_BUILD_TIMEOUT_SECONDS, separate_stderr=True)
        observed = {key: outcome[key] for key in ("state", "exit_code")}
        observed["stdout_sha256"] = outcome["log"]["sha256"]
        if name == "ui_artifact" and outcome["state"] == "PASSED":
            pattern = r"UI ([0-9a-f]{64}) verified: ([1-9][0-9]*) files, ([1-9][0-9]*) content bytes"
            parsed = re.fullmatch(pattern, Path(outcome["log"]["path"]).read_text().strip())
            if parsed is not None and parsed[1] == tree:
                observed.update(tree=tree, files=int(parsed[2]), content_bytes=int(parsed[3]))
            else:
                observed.update(state="UNVERIFIED", detail="Verified UI artifact differs from the Release UI tree")
        if name == "ui_unit" and outcome["state"] == "PASSED":
            summary = read_json(Path(outcome["log"]["path"]))
            if (summary["success"] is True and summary["numPassedTestSuites"] > 0 and summary["numPassedTests"] > 0
                    and summary["numFailedTestSuites"] == summary["numFailedTests"] == 0):
                observed.update(suites=summary["numPassedTestSuites"], tests=summary["numPassedTests"])
            else:
                observed.update(state="UNVERIFIED", detail="Current UI unit test summary is incomplete")
        observations[name] = observed
    return observations


def capture_storage(output, target_dir, retained):
    if not retained:
        return TemporaryDirectory(prefix="run-", dir=output.parent)
    parent = Path(retained)
    require(parent.is_absolute() and target_dir in parent.parents and parent.resolve() == parent,
            "Current verification output escaped the build target")
    parent.mkdir(parents=True, exist_ok=True)
    return nullcontext(mkdtemp(prefix="phase-one-", dir=parent))


def capture():
    """Run the seven normal commands on one shared Release, keeping raw receipts when requested."""
    output = summary_path()
    output.parent.mkdir(parents=True, exist_ok=True)
    target_dir = target()
    old = {key: os.environ.get(key) for key in (
        "CARGO_TARGET_DIR", RECEIPT_ENV, WORKER_ROOT_ENV, NATIVE_TESTS_ENV, SEMANTIC_ENV,
        TEST_MACROS_ENV, TOKIO_PIN_ENV, TEST_LAYOUT_ENV, CONTRACT_RULES_ENV,
        legal_cargo.ENVIRONMENT,
    )}
    os.environ["CARGO_TARGET_DIR"] = str(target_dir)
    try:
        with capture_storage(output, target_dir, old[WORKER_ROOT_ENV]) as directory:
            scratch = Path(directory)
            os.environ[WORKER_ROOT_ENV] = str(scratch / "workers")
            current, inputs = identity(scratch, "before")
            release = scratch / "release"
            release.mkdir()
            path = release / "build-receipt.json"
            result = {"schema_version": 1, "phase": "P01", "at_utc": datetime.now(UTC).isoformat(), **current}
            try:
                prior = None
                if old[RECEIPT_ENV]:
                    try:
                        prior = BuildReceipt.load(release, copy_events=False)
                        require("workspace_tests_sha256" in prior.manifest
                                and "--workspace" in prior.manifest["command"],
                                "Only a complete current workspace test run can supply the shared Release")
                    except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as invalid:
                        print(f"Rebuilding the shared Release: {invalid}", flush=True)
                        prior = None
                if prior is None:
                    code = prepare(release, True, run_tests=True)
                else:
                    path, release = prior.path, prior.path.parent
                    code = read(release / "workspace-tests.json")["command_exit_code"]
                require(path.is_file(), f"Current workspace Release did not produce a build (exit {code})")
            except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as failure:
                record_path = release / "cargo-terminal.json"
                terminal = read(record_path) if record_path.is_file() else {}
                result["release"] = {"exit_code": terminal.get("exit_code"), "state": "UNVERIFIED",
                                     "source_sha256": current["source_sha256"], "cargo_events_sha256": None,
                                     "detail": str(failure).replace(str(scratch) + "/", "")}
                result["commands"] = [{"command": command, "exit_code": None, "state": "NOT_RUN",
                                       "coverage": "incomplete"} for command in COMMANDS_BY_GATE.values()]
                return save_current(output, result)
            build = read(path)
            require(all(build[key] == current[key] for key in ("source_sha256", "toolchain", "source_bindings_sha256")),
                    "The current shared Release source changed")
            os.environ[RECEIPT_ENV] = str(path)
            os.environ.pop(NATIVE_TESTS_ENV, None)
            os.environ.pop(TEST_MACROS_ENV, None)
            os.environ.pop(TOKIO_PIN_ENV, None)
            os.environ.pop(TEST_LAYOUT_ENV, None)
            os.environ.pop(CONTRACT_RULES_ENV, None)
            os.environ.pop(legal_cargo.ENVIRONMENT, None)
            catalogue = None
            native = None
            if ROOT in scratch.parents:
                try:
                    catalogue, native = capture_native_cases(path, scratch / "native")
                    os.environ[NATIVE_TESTS_ENV] = str(catalogue)
                except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as failure:
                    native = {"state": "UNVERIFIED", "detail": str(failure).replace(str(ROOT) + "/", "")}
            os.environ.pop(SEMANTIC_ENV, None)
            semantic = capture_semantics(scratch, target_dir)
            if catalogue is not None and semantic["state"] == "PASSED":
                try:
                    native["test_macros"] = capture_test_macros(scratch, target_dir, path, catalogue)
                except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as failure:
                    native["test_macros"] = {"state": "UNVERIFIED", "detail": str(failure).replace(str(ROOT) + "/", "")}
            if semantic["state"] == "PASSED":
                semantic["test_layout"] = capture_test_layout(scratch, target_dir)
            directory = scratch / "legal-cargo"
            cargo_profiles = {"state": "UNVERIFIED"}
            if ROOT in scratch.parents:
                try:
                    cargo_profiles = {"state": "PASSED", "profiles": legal_cargo.capture(directory, target_dir)}
                    os.environ[legal_cargo.ENVIRONMENT] = str(directory)
                except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as failure:
                    cargo_profiles["detail"] = str(failure).replace(str(scratch) + "/", "")
            try:
                quality = quality_checks(scratch / "quality-checks", target_dir, build)
            except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as failure:
                quality = {"detail": str(failure).replace(str(scratch) + "/", "")}
            reports = {}
            # The architecture entry reuses the actual OPC UA compiler cases from Contracts.
            order = ["contracts", *(name for name in COMMANDS_BY_GATE if name != "contracts")]
            for name in order:
                command = COMMANDS_BY_GATE[name]
                try:
                    gate_result = summarize(command, scratch / name, inputs)
                except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as failure:
                    # Child output can still be used for local diagnosis during this run.
                    gate_result = {"command": command, "exit_code": None, "state": "UNVERIFIED",
                                   "coverage": "incomplete", "detail": str(failure).replace(str(ROOT) + "/", "")}
                reports[name] = gate_result
                if name == "contracts" and gate_result["exit_code"] == 0 and gate_result["coverage"] == "complete":
                    os.environ[CONTRACT_RULES_ENV] = str(scratch / name)
                print(f"{command} {gate_result['state']} (exit {gate_result['exit_code']}, {gate_result['coverage']})",
                      flush=True)
            after, _ = identity(scratch, "after")
            result.update(release={"exit_code": code, "source_sha256": build["source_sha256"],
                                   "cargo_events_sha256": build["cargo_events_sha256"], "tests": test_totals(release),
                                   "ui_tree": build.get("external_inputs", {}).get("ui_tree")},
                          commands=[reports[name] for name in COMMANDS_BY_GATE],
                          native_tests=native, semantic_scopes=semantic, cargo_profiles=cargo_profiles,
                          quality_checks=quality)
            if after != current:
                result["input_changes"] = sorted(key for key, previous in current.items() if after[key] != previous)
            return save_current(output, result)
    finally:
        for key, value in old.items():
            if value is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = value


def verify_structure(result, current, *, commands=PLAN_COMMANDS):
    """Validate source and command identities in the retained summary without raw artifacts."""
    require(not result.get("input_changes"),
            "Phase-01 inputs changed during the recorded run: " + ", ".join(result.get("input_changes", ())))
    require(result["schema_version"] == 1 and result["phase"] == "P01"
            and all(result.get(key) == value for key, value in current.items()),
            "Current result summary is from different source or toolchain inputs")
    release = result["release"]
    rows = result["commands"]
    exact_keys((row["command"] for row in rows), commands, "current command result set")
    frozen = result.get("frozen_nonperformance")
    if frozen is not None:
        from release.public_release import publication_commit

        require(frozen["commit"] == publication_commit() and
                all(SHA256.fullmatch(frozen[field]) for field in ("source_sha256", "verification_inputs_sha256")),
                "The retained non-performance evidence is for another product or verification identity")
    require(release["source_sha256"] == current["source_sha256"], "Current shared Release uses different source inputs")
    if release.get("state") == "UNVERIFIED":
        require(release["cargo_events_sha256"] is None and release["detail"]
                and all(row["state"] == "NOT_RUN" and row["coverage"] == "incomplete" for row in rows),
                "Unverified workspace Release cannot support verified command results")
        return
    require(type(release["exit_code"]) is int and SHA256.fullmatch(release["cargo_events_sha256"]),
            "Current result summary lacks a shared Release outcome")
    for row in rows:
        require(row["coverage"] in {"complete", "incomplete"}, f"Unknown coverage for {row['command']}")
        if row["coverage"] == "complete":
            require(row["state"] == "PASSED" and type(row["exit_code"]) is int and row["exit_code"] == 0
                    and bool(SHA256.fullmatch(row.get("report_sha256") or "")),
                    f"Complete coverage lacks a verified successful result: {row['command']}")
            gate = row["command"].split()[2]
            if gate != "architecture":
                require(type(row.get("worker_exit")) is int and row["worker_exit"] == 0,
                        f"Complete coverage lacks a successful {gate} worker")
            claims = row.get("claims")
            require(isinstance(claims, dict), f"Complete coverage lacks verified obligations: {row['command']}")
            exact_keys(claims["sources"], source_claims(gate).keys(), f"{gate} verified source items")
            exact_keys(claims["rules"], PLAN_RULES if row["command"] == COMMANDS_BY_GATE["audit"] else set(),
                       f"{gate} verified rules")
            exact_keys(claims["invariants"], PLAN_INVARIANTS if gate == "system" else set(),
                       f"{gate} verified invariants")


def combine_frozen_local(frozen, frozen_identity, local, system_log, publication, performance, current):
    """Assemble the normal outcomes from the same product and the current Performance decision."""
    from release.public_release import publication_commit, verify_publication
    from system.verify_foundation import registered_cases

    commands = PLAN_COMMANDS - {COMMANDS_BY_GATE["system"], COMMANDS_BY_GATE["performance"]}
    verify_structure(frozen, frozen_identity, commands=commands)
    recorded = {row["command"]: row for row in frozen["commands"]}
    retained = {COMMANDS_BY_GATE[name] for name in ("config", "schema")
                if recorded[COMMANDS_BY_GATE[name]]["coverage"] == "complete"}
    verify_structure(local, current, commands=commands - retained)
    commit = publication_commit()
    records = [json.loads(line) for line in system_log.read_text().splitlines() if line.startswith("{")]
    (system,) = [record for record in records if record.get("phase") == "P01"]
    require(system["state"] == "PASSED" and system["exit_code"] == 0 and system["coverage"] == "complete"
            and system["scope"] == "current_registered_baseline_cases"
            and system["passed"] == len(registered_cases())
            and system["missing_source_scenarios"] == [] and system["invariants_outside_registry"] == []
            and system["failed_cases"] == {} and all(not system[key] for key in (
                "environment_stop", "runner_error",
            )), "The frozen System input is not a completed normal command")
    abi = system["native_abi_layout"]
    require(abi["structures"] > 0 and abi["field_offsets"] > 0 and SHA256.fullmatch(abi["cargo_events_sha256"]),
            "The frozen System outcome lacks the actual C and Rust layout")
    verify_publication(publication, frozen_identity["source_sha256"])
    system_row = {
        "command": COMMANDS_BY_GATE["system"], "state": "PASSED", "exit_code": system["exit_code"],
        "worker_exit": 0, "scope": system["scope"], "coverage": system["coverage"],
        "report_sha256": digest(system_log), "native_abi_layout": abi, "publication": publication,
        "claims": {"sources": sorted(source_claims("system")), "rules": [], "invariants": sorted(PLAN_INVARIANTS)},
    }
    rows = {row["command"]: row for row in (*local["commands"], system_row, performance)}
    rows.update({name: recorded[name] for name in retained})
    result = {
        **local, **current, "commands": [rows[name] for name in COMMANDS_BY_GATE.values()],
        "frozen_nonperformance": {"commit": commit, **{key: frozen_identity[key] for key in (
            "source_sha256", "verification_inputs_sha256",
        )}, "retained_commands": sorted({system_row["command"], *retained})},
    }
    verify_structure(result, current)
    return result


def require_complete_commands(result):
    require(not result.get("input_changes"),
            "Phase-01 inputs changed during the recorded run: " + ", ".join(result.get("input_changes", ())))
    release = result["release"]
    require(release.get("state") != "UNVERIFIED" and release["exit_code"] == 0,
            "The current shared Release failed: " + release.get("detail", f"exit {release['exit_code']}"))
    remaining = [f"{row['command']} (exit {row['exit_code']})"
                 for row in result["commands"] if row["coverage"] != "complete"]
    require(not remaining, "Current commands are incomplete: " + ", ".join(remaining))
    from performance.observe_dirty import approved_baseline_limits
    from performance.observe_zero_rules import REGISTRY

    measurement_policy = read(REGISTRY)
    limits = approved_baseline_limits(measurement_policy)
    if limits:
        performance = next(row for row in result["commands"] if row["command"] == COMMANDS_BY_GATE["performance"])
        scales = performance.get("dirty", {}).get("scales")
        require(isinstance(scales, list), "The performance result lacks actual fixed-change outcomes")
        limited = [row for row in scales if row.get("baseline_status") == "limited"]
        exact_keys(((row["points"], row["changed"]) for row in limited), limits.keys(), "limited fixed-change results")
        for row in limited:
            limit = limits[row["points"], row["changed"]]
            pairs = limit["original_valid_pairs"]
            require(row["scope"] == "fixed_dirty" and row["complete"] is True
                    and row["successful_candidate_rounds"] >= measurement_policy["comparison"]["minimum_pairs"]
                    and row["candidate_medians"] and row["original_valid_pairs"] == pairs
                    and row["thermally_matched_pairs"] == pairs and row["original_failure"] == limit["original_failure"]
                    and row["original_pair_subset"] == {"valid_pairs": pairs, **limit["original_pair_subset"]}
                    and row["throughput_ratio"] is None and row["confirmed_throughput_ratio"] is None,
                    "An approved fixed-change exception lacks its actual candidate or historical result")
    totals = release.get("tests", {})
    require(totals.get("suites", 0) > 0 and totals.get("passed", 0) > 0 and totals.get("failed") == 0,
            "Current Release lacks its successful workspace test results")
    profiles = result.get("cargo_profiles", {})
    require(profiles.get("state") == "PASSED" and set(profiles.get("profiles", {})) == set(legal_cargo.PROFILES)
            and all(row.get("roots", 0) > 0 and row.get("units", 0) > 0
                    and SHA256.fullmatch(row.get("events_sha256", "")) for row in profiles["profiles"].values()),
            "Current Release lacks the four strict Clippy profile outcomes")
    ui = result.get("ui_checkout", {})
    require(ui.get("clean") is True and ui.get("head") == ui.get("gitlink")
            and re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}", ui.get("head") or ""),
            "Current UI checkout must match the clean recorded Gitlink")
    checks = result.get("quality_checks", {})
    for name in ("fmt", "ui_artifact", "ui_lint", "ui_unit", "ui_typecheck", "ui_e2e_typecheck"):
        row = checks.get(name, {})
        require(row.get("state") == "PASSED" and type(row.get("exit_code")) is int and row["exit_code"] == 0
                and SHA256.fullmatch(row.get("stdout_sha256", "")),
                f"Missing current successful {name} outcome")
    require(checks["ui_unit"].get("suites", 0) > 0 and checks["ui_unit"].get("tests", 0) > 0,
            "The current UI unit test command lacks real successful cases")
    require(SHA256.fullmatch(release.get("ui_tree") or "") and release["ui_tree"] == checks["ui_artifact"].get("tree"),
            "Current Release lacks its verified embedded UI tree")


def verify(*, required=False):
    """Read the actual current result summary and report any incomplete gates."""
    output = summary_path()
    if not output.is_file():
        require(not required, "Current Phase-01 results are missing. Run check.py --run from the main checkout")
        return None
    result = read(output)
    with TemporaryDirectory(prefix="source-", dir=output.parent) as directory:
        current, _ = identity(Path(directory), "current")
    verify_structure(result, current)
    if required:
        require_complete_commands(result)
        from release.public_release import verify_publication

        system = next(row for row in result["commands"] if row["command"] == COMMANDS_BY_GATE["system"])
        frozen = result.get("frozen_nonperformance")
        source = result["release"]["source_sha256"] if frozen is None else frozen["source_sha256"]
        release_sources = verify_publication(system.get("publication"), source)
        sources = {identity for row in result["commands"] for identity in row["claims"]["sources"]}
        exact_keys(sources | release_sources, PLAN_SOURCE_ITEMS, "verified Phase-01 source items")
    return result
