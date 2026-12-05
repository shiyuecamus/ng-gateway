#!/usr/bin/env python3.13
"""Regenerate management declarations from the locked Rust wire roots."""

import argparse
from functools import cache
import json
import os
import sys
from pathlib import Path
import shutil
import subprocess
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from check import DIRECTORY, ROOT, digest, exact_keys, require, unique_object

LOCKED_TOOL = ROOT / "ng-gateway-xtask/tests/fixtures/policy/CT007/directional_schema"
TOOL_FILES = {
    "package.json": LOCKED_TOOL / "package.json",
    "pnpm-lock.yaml": LOCKED_TOOL / "pnpm-lock.yaml",
    "page_contract_codegen.mjs": DIRECTORY / "contracts/page_contract_codegen.mjs",
}
UI_WORKSPACE = ROOT / "ng-gateway-ui"
UI = UI_WORKSPACE / "apps/web-antd"
UI_TYPES = UI / "src/api/generated"
LOG_TYPES = UI_WORKSPACE / "packages/effects/layouts/src/widgets/preferences/blocks/logging/generated"
SHARED_TYPES = UI_WORKSPACE / "packages/types/src/generated"
SHARED_RESOURCES = {"network", "ws-monitor", "ws-metrics"}
LOG_RESOURCES = {"system-logs", "system-log-cleanup", "system-log-download"}
BINARY_RESPONSE = "system-log-download"
CONTRACTS = ROOT / "ng-gateway-contracts"
CASE_REGISTRY = DIRECTORY / "contracts/contract-cases.json"
DIRECTIONAL_CONTRACTS = {
    "lifecycle": ("lifecycle", "status"),
    "action-create": ("action", "create"),
    "action-update": ("action", "update"),
    "action-detail": ("action", "detail"),
    "action-list": ("action", "list"),
    "app-sub-create": ("app_sub", "create"),
    "app-sub-update": ("app_sub", "update"),
    "app-delete": ("app", "delete"),
    "app-queue-change": ("app_queue", "change"),
    "auth-login": ("identity", "login"),
    "auth-password": ("identity", "password"),
    "auth-ticket": ("identity", "ticket"),
    "auth-profile": ("identity", "profile"),
    "certificate": ("certificate", "preview"),
    "channel-update": ("channel", "update"),
    "channel-create": ("channel", "create"),
    "channel-detail": ("channel", "detail"),
    "channel-list": ("channel", "list"),
    "device-update": ("device", "update"),
    "device-create": ("device", "create"),
    "device-detail": ("device", "detail"),
    "device-list": ("device", "list"),
    "device-directory": ("device_directory", "browse"),
    "point-update": ("point", "update"),
    "point-create": ("point", "create"),
    "point-detail": ("point", "detail"),
    "point-list": ("point", "list"),
    "control-detail": ("control", "detail"),
    "control-cancel": ("control", "cancel"),
    "control-reconcile": ("control", "reconcile"),
    "system-logs": ("system_logs", "list"),
    "system-log-cleanup": ("system_logs", "cleanup"),
    "system-log-download": ("system_logs", "download"),
    "ws-monitor": ("monitor", "stream"),
    "ws-metrics": ("metrics", "stream"),
    "network": ("network", "configuration"),
    "engineering-mapping": ("engineering::publication", "mapping"),
    "engineering-publication": ("engineering::publication", "publication"),
    "engineering-publish": ("engineering::publication", "publish"),
    "engineering-contract": ("engineering::publication", "contract"),
    "engineering-compare": ("engineering::comparison", "compare"),
    "engineering-browse": ("engineering::browse", "browse"),
    "engineering-capture": ("engineering", "capture"),
    "engineering-commit": ("engineering", "commit"),
    "engineering-preview": ("engineering", "preview"),
}
RESOURCES = (
    "role", "user", "app-sub", "point", "device", "driver", "plugin", "action", "channel", "app",
    "control-history", *DIRECTIONAL_CONTRACTS,
)


@cache
def registered_cases():
    """Read the cases also used by the Contracts entry and its final verifier."""
    rows = json.loads(CASE_REGISTRY.read_bytes(), object_pairs_hook=unique_object)["cases"]
    cases = {row["id"]: row for row in rows}
    require(len(cases) == len(rows), "Duplicate registered contract case")
    return cases


def root_coordinates(resource):
    """Locate the registered Rust case, schema output variable and UI names."""
    if resource in DIRECTIONAL_CONTRACTS:
        module, operation = DIRECTIONAL_CONTRACTS[resource]
        file_prefix = resource
        case_id = "app-sub-patch" if resource == "app-sub-update" else resource
    else:
        module, operation, file_prefix = resource.replace("-", "_"), "page", f"{resource}-page"
        case_id = resource if resource == "control-history" else file_prefix
    case_id = f"{case_id}-directional-roots"
    cases = registered_cases()
    require(case_id in cases, f"Missing directional contract case: {case_id}")
    case = cases[case_id]
    schema_test = case["name"]
    require(case["package"] == "ng-gateway-contracts" and case["target"] == "lib"
            and schema_test.startswith(f"management::{module}::"),
            f"Directional contract case has the wrong Cargo owner: {case_id}")
    family = module.split("::", 1)[0].upper()
    output_variable = f"NG_GATEWAY_{family}_{operation.upper()}_SCHEMA_OUTPUT"
    return case_id, schema_test, output_variable, file_prefix


def prepare_tool(tool):
    """Copy the original generator and the package manager's locked inputs."""
    for name, path in TOOL_FILES.items():
        shutil.copyfile(path, tool / name)
    package = json.loads((tool / "package.json").read_bytes())
    return ["corepack", package["packageManager"]]


def install_command(pnpm):
    """Install only dependencies resolved by the committed generator lock."""
    return [*pnpm, "install", "--frozen-lockfile", "--ignore-scripts"]


def generate_command(tool, resource, directory):
    """Use the original Ajv, declaration generator and UI formatting check."""
    return ["node", str(tool / "page_contract_codegen.mjs"), resource, str(directory / "schema"),
            str(directory / "typescript"), str(declaration_directory(root_coordinates(resource)[3]))]


def declaration_directory(file_prefix):
    """Locate the code that consumes each generated contract."""
    if file_prefix in SHARED_RESOURCES:
        return SHARED_TYPES
    return LOG_TYPES if file_prefix in LOG_RESOURCES else UI_TYPES


def declaration_names(file_prefix):
    """Name the JSON directions of the actual endpoint."""
    directions = ("request",) if file_prefix == BINARY_RESPONSE else ("request", "view")
    return [f"{file_prefix}-{direction}.d.ts" for direction in directions]


def schema_output_names(resource):
    """List the Rust schema fixtures emitted by this endpoint."""
    if resource == BINARY_RESPONSE:
        return ("input.schema.json",)
    return ("input.schema.json", "output.schema.json", "response.json")


def compare_declarations(directory, file_prefix):
    """Compare generated bytes with the actual UI declaration paths."""
    for name in declaration_names(file_prefix):
        require((directory / "typescript" / name).read_bytes()
                == (declaration_directory(file_prefix) / name).read_bytes(),
                f"Generated UI declaration changed: {name}")


def consumer_command(pnpm, file_prefix):
    """Run the lockfile's TypeScript against the actual UI import paths."""
    return [*pnpm, "exec", "tsc", "--strict", "--noEmit", "--target", "es2022",
            "--module", "esnext", "--moduleResolution", "bundler",
            str(UI / "tests/types" / f"{file_prefix}.ts")]


def generate(resource, directory, check):
    """Generate one resource into a new directory and optionally verify its UI declarations."""
    directory.mkdir()
    _, schema_test, output_variable, file_prefix = root_coordinates(resource)
    subprocess.run(
        ["cargo", "test", "--locked", "--release", "-p", "ng-gateway-contracts", "--lib",
         schema_test, "--", "--exact", "--test-threads=1"],
        cwd=ROOT, env={**os.environ, output_variable: str(directory / "schema")}, check=True,
    )
    with tempfile.TemporaryDirectory(prefix="tool-", dir=directory) as temporary:
        tool = Path(temporary)
        pnpm = prepare_tool(tool)
        subprocess.run(install_command(pnpm), cwd=tool, check=True)
        subprocess.run(generate_command(tool, resource, directory), cwd=UI_WORKSPACE, check=True)
        if check:
            compare_declarations(directory, file_prefix)
            subprocess.run(consumer_command(pnpm, file_prefix), cwd=tool, check=True)


def qualification_inputs():
    """Bind the generator sources and actual UI contract and formatting inputs."""
    lint = UI_WORKSPACE / "internal/lint-configs"
    management_control = CONTRACTS / "src/management/control"
    inputs = {
        Path(__file__).resolve(), CASE_REGISTRY, *TOOL_FILES.values(), UI / "package.json",
        *(UI_WORKSPACE / name for name in ("package.json", "pnpm-lock.yaml", "pnpm-workspace.yaml",
                                          ".prettierrc.mjs", "eslint.config.mjs")),
        lint / "eslint-config/package.json", lint / "prettier-config/package.json",
        lint / "prettier-config/index.mjs",
        *(lint / "eslint-config/src").rglob("*.ts"),
        management_control / "observation.rs",
        CONTRACTS / "src/management/schema.rs",
        CONTRACTS / "src/management/metrics/snapshot.rs",
        *(CONTRACTS / "src/management/network" / name for name in ("request.rs", "response.rs")),
        *(CONTRACTS / "src/management/engineering" / name for name in ("request.rs", "asset.rs")),
        *((CONTRACTS / "src/management/engineering/browse").glob("*.rs")),
        *((CONTRACTS / "src/management/engineering/publication").rglob("*.rs")),
        ROOT / "ng-gateway-sdk/src/engineering/declarations.rs",
        ROOT / "ng-gateway-sdk/src/engineering/namespaces.rs",
        ROOT / "ng-gateway-domain/src/domain/engineering_goose.rs",
    }
    management = CONTRACTS / "src/management"
    for resource in RESOURCES:
        case_id, _, _, prefix = root_coordinates(resource)
        source = ROOT / registered_cases()[case_id]["source"]
        require(source.is_relative_to(CONTRACTS) and source.resolve() == source and source.is_file(),
                f"Directional contract source is missing or misplaced: {case_id}")
        inputs.add(source)
        module = (DIRECTIONAL_CONTRACTS[resource][0] if resource in DIRECTIONAL_CONTRACTS
                  else resource.replace("-", "_"))
        module_path = management.joinpath(*module.split("::"))
        definitions = [path for path in (module_path.with_suffix(".rs"), module_path / "mod.rs")
                       if path.is_file()]
        require(len(definitions) == 1, f"Management contract root is missing or ambiguous: {module}")
        (definition,) = definitions
        inputs.add(definition)
        inputs.add(UI / "tests/types" / f"{prefix}.ts")
        inputs.update(declaration_directory(prefix) / name for name in declaration_names(prefix))
    return inputs


def record_stage(argv, cwd, log, *, timeout=120):
    """Retain the stage's command, exit status and raw diagnostics."""
    from execution import run_recorded, save

    terminal = {"argv": argv, "cwd": str(cwd), "exit_code": None, "state": "RUNNER_ERROR"}
    try:
        status, stdout = run_recorded(argv, log, cwd=cwd, timeout=timeout)
        terminal.update(exit_code=status, state="FAILED" if status else "PASSED")
    except subprocess.TimeoutExpired:
        terminal["state"] = "TIMEOUT"
        raise
    finally:
        terminal["logs_sha256"] = {
            path.name: digest(path)
            for suffix in (".stdout", ".stderr")
            if (path := log.with_suffix(suffix)).is_file()
        }
        save(log.with_suffix(".json"), terminal)
    require(status == 0, f"Directional contract stage failed: {log.with_suffix('.stderr')}")
    return stdout


def qualify(directory, cases):
    """Generate and check all registered roots from the bound Contracts Release cases."""
    from execution import save
    from rust_cases import verify_case

    directory = directory.resolve()
    directory.mkdir()
    report = {"state": "FAILED", "profile": "release", "inputs_sha256": {},
              "roots": [], "cases": [], "outputs_sha256": {}}
    try:
        inputs = {path.relative_to(ROOT).as_posix(): digest(path) for path in sorted(qualification_inputs())}
        report["inputs_sha256"] = inputs
        known = {root_coordinates(resource)[0] for resource in RESOURCES}
        bound = [row for row in cases if row["id"] in known]
        exact_keys((row["id"] for row in bound), known, "directional management contract cases")
        by_id = {row["id"]: row for row in bound}
        binaries = {Path(row["artifact"]): row["artifact_sha256"] for row in bound}
        require(all(path.is_absolute() and path.resolve(strict=True) == path and path.is_file()
                    and digest(path) == sha for path, sha in binaries.items()),
                "Directional contract artifacts changed before generation")
        with tempfile.TemporaryDirectory(prefix="tool-", dir=directory) as temporary:
            tool = Path(temporary)
            pnpm = prepare_tool(tool)
            record_stage(install_command(pnpm), tool, directory / "tool-install", timeout=300)
            for resource in RESOURCES:
                case_id, schema_test, output_variable, prefix = root_coordinates(resource)
                row = by_id[case_id]
                artifact = Path(row["artifact"])
                require(row["package"] == "ng-gateway-contracts" and row["target"] == "lib"
                        and row["name"] == schema_test and row["state"] == "PASSED"
                        and row["artifact_sha256"] == binaries[artifact],
                        f"Directional root lacks its bound Rust case: {case_id}")
                root = directory / resource
                root.mkdir()
                generation = record_stage(
                    ["env", f"{output_variable}={root / 'schema'}", str(artifact), schema_test,
                     "--exact", "--test-threads=1"],
                    CONTRACTS, root / "rust",
                )
                require(verify_case(generation, schema_test),
                        f"Directional root did not execute its exact Rust case: {case_id}")
                record_stage(generate_command(tool, resource, root), UI_WORKSPACE, root / "generator")
                compare_declarations(root, prefix)
                record_stage(consumer_command(pnpm, prefix), tool, root / "consumer")
                outputs = [*(root / "schema" / name for name in schema_output_names(resource)),
                           *(root / "typescript" / name for name in declaration_names(prefix))]
                report["outputs_sha256"].update(
                    (path.relative_to(directory).as_posix(), digest(path)) for path in outputs
                )
                report["roots"].append(resource)
                report["cases"].append({"resource": resource, "id": case_id, "name": schema_test,
                                        "artifact": str(artifact), "artifact_sha256": binaries[artifact],
                                        "schema_output_variable": output_variable})
        require(all(digest(ROOT / name) == sha for name, sha in inputs.items())
                and all(digest(path) == sha for path, sha in binaries.items()),
                "Directional contract inputs changed during generation")
        report["state"] = "PASSED"
    except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as error:
        report["error"] = str(error)
        raise
    finally:
        save(directory / "report.json", report)
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("resource", choices=("all", *RESOURCES), help="management contract")
    parser.add_argument("directory", type=Path, help="new directory for the generated contracts")
    parser.add_argument("--check", action="store_true", help="compare the UI types and compile their consumer")
    args = parser.parse_args()
    directory = args.directory.resolve()
    if args.resource == "all":
        directory.mkdir()
        for resource in RESOURCES:
            generate(resource, directory / resource, args.check)
    else:
        generate(args.resource, directory, args.check)


if __name__ == "__main__":
    main()
