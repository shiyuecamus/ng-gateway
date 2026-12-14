"""Capture and verify a single current foundation result summary."""

from contextlib import nullcontext
from datetime import UTC, datetime
import json
import os
from pathlib import Path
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
from evidence import DIRECTORY, ROOT, SHA256, digest, evaluate, require, unique_object
from catalogue import COMMANDS_BY_GATE
from command_receipt import COMMAND_TIMEOUT_SECONDS, command_inputs, read_json, record, verify_command, worker_outcome
from execution import CONTRACT_RULES_ENV, MAXIMUM_LOG_BYTES, RECEIPT_ENV, WORKER_ROOT_ENV, execute
from architecture.native_test_cases import CATALOGUE_ENV as NATIVE_TESTS_ENV, capture as capture_native_cases

CARGO_PROFILES_ENV = "NG_GATEWAY_CARGO_PROFILE_EVIDENCE"
SEMANTIC_ENV = "NG_GATEWAY_SEMANTIC_EVIDENCE"
TEST_LAYOUT_ENV = "NG_GATEWAY_TEST_LAYOUT_EVIDENCE"


def target():
    return Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target").resolve()


def summary_path():
    return target() / "foundation" / "current-results.json"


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
                "source_sha256": evaluate("ui_sources")["source_sha256"]}
    except (OSError, ValueError, subprocess.SubprocessError):
        return {"gitlink": expected, "head": None, "clean": False}


def identity(scratch, name):
    inputs = workspace_inputs(scratch / name, input_paths())
    verification = {path.relative_to(ROOT).as_posix(): digest(path) for path in command_inputs("contracts")
                    if path.relative_to(ROOT).as_posix() not in inputs}
    return {"source_sha256": source_identity(inputs), "toolchain": toolchain(),
            "source_bindings_sha256": evaluate("bindings")["sha256"],
            "verification_inputs_sha256": source_identity(verification), "ui_checkout": ui_checkout()}, inputs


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
    layout = report.get("module_layout") or {}
    for name, proof in (("default", report.get("compiled_use_sites")),
                        ("test", layout.get("compiled_test_use_sites"))):
        findings = (proof or {}).get("findings", [])
        if findings:
            remaining.setdefault("rust_use_sites", {})[name] = {
                "count": len(findings),
                "locations": [{key: row[key] for key in ("rule", "rule_id", "file", "line", "column",
                                                         "cargo_root", "expected_name") if key in row}
                              for row in findings[:256]],
            }
    if "family_reports" in report:
        remaining["architecture_findings"] = {
            family: {
                severity: sum(counts[producer][severity] for producer in ("authored_rows", "other_producer_rows"))
                for severity in ("hard", "review")
            }
            for family, counts in report["family_reports"].items()
        }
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
    gate = command.split()[3]
    observed = {"command": command, "exit_code": outer["exit_code"], "state": outer["state"],
                "worker_exit": None, "coverage": "incomplete", "report_sha256": None}
    if gate == "architecture" and outer["exit_code"] != 0:
        stderr = output / "command.stderr"
        if stderr.is_file() and stderr.stat().st_size <= MAXIMUM_LOG_BYTES:
            errors = [line for line in stderr.read_text(errors="replace").splitlines() if "Error:" in line]
            if errors:
                observed["diagnostic"] = errors[-1][:512].replace(str(ROOT) + "/", "")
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
                    for rule in ("FD004", "FD005", "RS007")
                }
            if "cases" in payload:
                observed["cases"] = {"passed": payload["passed"], "registered": len(payload["cases"])}
            if gate == "system":
                for field in ("native_abi_layout", "retired_paths"):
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
            observed["claims"] = evaluate("claims", command=command, report=payload)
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
            str(DIRECTORY / "architecture/semantic.toml"), str(output), "--qualify-rules"]
    terminal = execute(args, output, target_dir, ANALYSIS_TIMEOUT_SECONDS + FIXTURE_TIMEOUT_SECONDS + 100,
                       separate_stderr=True)
    if terminal["state"] != "PASSED":
        diagnostics = (output / "command.stderr").read_text(errors="replace").strip().splitlines()
        return {"state": terminal["state"], "exit_code": terminal["exit_code"],
                "detail": diagnostics[-1].replace(str(scratch) + "/", "") if diagnostics else terminal["runner_error"]}
    os.environ[SEMANTIC_ENV] = str(output)
    qualification = read(output / "rule-qualification-terminal.json")
    callers = read(output / "function-callers.json")["report"]["files"]
    return {"state": "PASSED" if qualification["exit_code"] == 0 else "INCOMPLETE",
            "exit_code": terminal["exit_code"], "inference_sha256": digest(output / "inference.json"),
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
    require(inventory_report["suite"] == "foundation" and inventory_report["scope"] == "first_party_architecture",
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
            str(DIRECTORY / "architecture/semantic.toml"), str(output), "--test-layout"]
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


def capture_benchmarks(directory, target_dir):
    """Run the approved compiler commands, leaving libtest and rejection diagnostics intact."""
    from execution import save

    directory.mkdir()
    for name, argv in evaluate("benchmark_commands").items():
        output = directory / name
        output.mkdir()
        outcome = execute(argv, output, target_dir, SCOPED_BUILD_TIMEOUT_SECONDS,
                          separate_stderr=True, log_name="cargo-test.stdout")
        save(output / "terminal.json", outcome)
    return evaluate("benchmark_profiles", directory=str(directory))


def capture_profiles(directory, target_dir):
    """Run each compiler invocation once and retain its original terminal and compiler inputs."""
    from execution import save

    directory.mkdir()
    for label, argv in evaluate("clippy_commands").items():
        output = directory / label
        output.mkdir()
        env = os.environ.copy()
        audit = label == "workspace_all_features" and "NG_GATEWAY_RUSTC_AUDIT_RECEIPTS" in env
        if audit:
            receipts = output / "compiler"
            receipts.mkdir()
            env["NG_GATEWAY_RUSTC_AUDIT_RECEIPTS"] = str(receipts)
        outcome = execute(argv, output, target_dir, SCOPED_BUILD_TIMEOUT_SECONDS,
                          separate_stderr=True, log_name="cargo.jsonl", environment=env)
        save(output / "terminal.json", outcome)
        require(outcome["state"] == "PASSED", f"Strict Cargo profile {label} ended {outcome['state']}")
        if audit:
            subprocess.run([sys.executable, "-B", str(DIRECTORY / "architecture/check_compiler_receipts.py"),
                            str(output / "cargo.jsonl"), str(receipts), env["NG_GATEWAY_RUSTC_AUDIT_LINTS"],
                            "clippy-driver"], check=True, cwd=ROOT, timeout=300)
    return evaluate("clippy_profiles", directory=str(directory))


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
            "ui_declarations": [
                "pnpm", "--dir", str(ui_root), "exec", "vue-tsc", "--project",
                "packages/@core/ui-kit/tabs-ui/tsconfig.json", "--declaration", "--emitDeclarationOnly",
                "--noEmit", "false", "--declarationMap", "false", "--incremental", "false",
                "--outDir", str(directory / "ui_declarations/out"),
            ],
            "ui_unit": ["pnpm", "--dir", str(ui_root), "exec", "vitest", "run", "--dom", "--reporter=json"],
            "ui_typecheck": ["pnpm", "--dir", str(ui), "run", "typecheck"],
            "ui_e2e_typecheck": ["pnpm", "--dir", str(ui), "run", "typecheck:e2e"],
        })
    observations = {}
    for name, command in checks.items():
        work = directory / name
        work.mkdir()
        outcome = execute(command, work, target_dir, SCOPED_BUILD_TIMEOUT_SECONDS, separate_stderr=True)
        try:
            observations[name] = evaluate("quality_observation", name=name, tree=tree, terminal=outcome)
        except (ValueError, OSError, subprocess.SubprocessError) as failure:
            observations[name] = {"state": "UNVERIFIED", "exit_code": outcome["exit_code"],
                                  "detail": str(failure), "stdout_sha256": outcome["log"]["sha256"]}
    return observations


def capture_storage(output, target_dir, retained):
    if not retained:
        return TemporaryDirectory(prefix="run-", dir=output.parent)
    parent = Path(retained)
    require(parent.is_absolute() and target_dir in parent.parents and parent.resolve() == parent,
            "Current verification output escaped the build target")
    parent.mkdir(parents=True, exist_ok=True)
    return nullcontext(mkdtemp(prefix="qualification-", dir=parent))


def capture(suite, gates):
    """Collect process facts in a single temporary Release directory for the requested commands."""
    output = summary_path() if suite == "foundation" else target() / suite / "current-results.json"
    output.parent.mkdir(parents=True, exist_ok=True)
    target_dir = target()
    old = {key: os.environ.get(key) for key in (
        "CARGO_TARGET_DIR", RECEIPT_ENV, WORKER_ROOT_ENV, NATIVE_TESTS_ENV, SEMANTIC_ENV,
        TEST_MACROS_ENV, TOKIO_PIN_ENV, TEST_LAYOUT_ENV, CONTRACT_RULES_ENV,
        CARGO_PROFILES_ENV,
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
            result = {"schema_version": 1, "suite": suite, "at_utc": datetime.now(UTC).isoformat(), **current}
            if suite != "architecture" and ROOT in scratch.parents:
                try:
                    result["benchmark_profiles"] = capture_benchmarks(scratch / "benchmarks", target_dir)
                except (OSError, KeyError, ValueError, subprocess.SubprocessError) as failure:
                    result["benchmark_failure"] = str(failure).replace(str(scratch) + "/", "")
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
                result["commands"] = [{"command": COMMANDS_BY_GATE[name], "exit_code": None, "state": "NOT_RUN",
                                       "coverage": "incomplete"} for name in gates]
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
            os.environ.pop(CARGO_PROFILES_ENV, None)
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
            if catalogue is not None and semantic.get("inference_sha256"):
                try:
                    native["test_macros"] = capture_test_macros(scratch, target_dir, path, catalogue)
                except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as failure:
                    native["test_macros"] = {"state": "UNVERIFIED", "detail": str(failure).replace(str(ROOT) + "/", "")}
            if semantic.get("inference_sha256"):
                semantic["test_layout"] = capture_test_layout(scratch, target_dir)
            directory = scratch / "legal-cargo"
            cargo_profiles = {"state": "UNVERIFIED"}
            if ROOT in scratch.parents:
                try:
                    cargo_profiles = {"state": "PASSED", "profiles": capture_profiles(directory, target_dir)}
                    os.environ[CARGO_PROFILES_ENV] = str(directory)
                except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as failure:
                    cargo_profiles["detail"] = str(failure).replace(str(scratch) + "/", "")
            try:
                quality = quality_checks(scratch / "quality-checks", target_dir, build)
            except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as failure:
                quality = {"detail": str(failure).replace(str(scratch) + "/", "")}
            reports = {}
            # The architecture entry reuses the actual OPC UA compiler cases from Contracts.
            order = ["contracts", *(name for name in gates if name != "contracts")]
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
                                   "cargo_events_sha256": build["cargo_events_sha256"], "tests": evaluate("release_totals", directory=str(release)),
                                   "ui_tree": build.get("external_inputs", {}).get("ui_tree")},
                          commands=[reports[name] for name in gates],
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


if __name__ == "__main__":
    scope, recheck, *selected = sys.argv[1:]
    if selected:
        capture(scope, selected)
    probe = Path(recheck)
    fresh, _ = identity(probe.parent, "recheck")
    with probe.open("x") as stream:
        json.dump(fresh, stream)
