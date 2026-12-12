#!/usr/bin/env python3.13
"""Check deployed configuration against the actual Gateway startup parser."""
import argparse
import json
import os
import re
import subprocess
import sys
import tomllib
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from build_receipt import (BuildReceipt, build_events, external_inputs, input_paths,
                           source_identity, toolchain, workspace_inputs)
from check import ROOT, digest, gate_source_items, require, source_bindings_identity
from execution import run_verifier

PACKAGE = "ng-gateway-bin"
BUILD_TARGET = "config_check"
DOCKER_CONFIG = "deploy/docker/resources/gateway.toml"
COMPOSE = (
    "deploy/compose/docker-compose.single.yaml",
    "deploy/compose/docker-compose.offline.yaml",
    "deploy/compose/docker-compose.observability.yaml",
)
TESTS = {
    "deployed_templates_use_the_startup_loader",
    "homebrew_checks_the_formula_rendered_configuration",
    "rejects_missing_malformed_and_unknown_configuration",
    "environment_overrides_use_the_same_value_limits",
    "launch_directory_and_missing_installation_suffix_resolve_independently",
}
WORKER_TIMEOUT_SECONDS = 1200


def command(argv, *, cwd=ROOT, env=None, input_bytes=None, timeout=60, log=None):
    """Run a bounded pipeline stage in the already owned process group."""
    result = subprocess.run(argv, cwd=cwd, env=env, input=input_bytes,
                            capture_output=True, check=False, timeout=timeout)
    if log is not None:
        log.with_suffix(".stdout").write_bytes(result.stdout)
        log.with_suffix(".stderr").write_bytes(result.stderr)
    if result.returncode:
        lines = result.stderr.decode(errors="replace").splitlines()
        raise RuntimeError(f"{argv[0]} returned {result.returncode}: {' '.join(lines[-5:])}")
    return result.stdout


def configuration_executables(messages, manifest, target, products):
    """Select the product binary and the configuration test harness from Cargo events."""
    executables = {}
    for name, kind, test_profile in ((PACKAGE, "bin", False), (BUILD_TARGET, "test", True)):
        paths = {item["executable"] for item in messages if item["reason"] == "compiler-artifact"
                 and item.get("executable") and item["manifest_path"] == str(manifest)
                 and item["target"]["name"] == name and item["target"]["kind"] == [kind]
                 and item["profile"]["test"] is test_profile}
        require(len(paths) == 1, f"Cargo omitted or repeated executable {name}")
        raw_path, = paths
        path = Path(raw_path).resolve(strict=True)
        owner = target / "release/deps" if test_profile else products / "release"
        require(str(path) == raw_path and path.parent == owner and path.is_file(),
                f"Executable escaped the Cargo target: {name}")
        executables[name] = path
    return executables


def configuration_artifacts(output, receipt):
    """Resolve both executables from this Cargo invocation's package identity and events."""
    metadata = json.loads(command(["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]))
    members = set(metadata["workspace_members"])
    packages = [entry for entry in metadata["packages"]
                if entry["id"] in members and entry["name"] == PACKAGE]
    require(len(packages) == 1, "Expected exactly one Gateway package")
    package = packages[0]
    root = Path(package["manifest_path"]).parent.resolve()
    event_path = output / "cargo-artifacts.stdout"
    if receipt is None:
        argv = ["cargo", "test", "--locked", "--release", "-p", PACKAGE, "--test", BUILD_TARGET,
                "--no-run", "--message-format=json-render-diagnostics"]
        events = command(argv, timeout=WORKER_TIMEOUT_SECONDS - 100, log=output / "cargo-build")
        event_path.write_bytes(events)
    messages = [item for item in build_events(event_path) if item.get("package_id") == package["id"]]
    target = Path(os.environ["CARGO_TARGET_DIR"]).resolve(strict=True)
    products = Path(receipt.manifest["artifact_target"]) if receipt else target
    return configuration_executables(messages, root / "Cargo.toml", target, products), root


def configuration_tests(output, executables, root):
    """Verify the exact expected terminal outcomes for the registered product fixtures."""
    raw = command([str(executables[BUILD_TARGET]), "--test-threads=1"], cwd=root, log=output / "config-tests",
                  env={**os.environ, f"CARGO_BIN_EXE_{PACKAGE}": str(executables[PACKAGE])})
    (output / "config-tests.log").write_bytes(raw)
    ordinary = raw.decode("utf-8")
    passed = re.findall(r"^test (\S+) \.\.\. ok$", ordinary, re.MULTILINE)
    require(len(passed) == len(TESTS) and set(passed) == TESTS
            and f"test result: ok. {len(TESTS)} passed; 0 failed; 0 ignored;" in ordinary,
            "Configuration tests did not execute the exact required case set")
    return sorted(TESTS)


def check_settings(binary, file, output, settings):
    """Pass rendered configuration through the same read-only product parser."""
    raw = command([str(binary), "--check-config", "--config", str(file)], cwd=output, env=settings, timeout=10)
    require(raw == b"Configuration is valid\n", "Gateway configuration test omitted its positive result")


def docker_compose(binary, output, template):
    """Trace actual Compose port declarations and settings without loading the operator file."""
    with template.open("rb") as config:
        configured = tomllib.load(config)
    current_port = configured["web"]["port"]
    environment = {name: os.environ[name] for name in ("HOME", "PATH") if name in os.environ}
    rows = []
    for relative in COMPOSE:
        raw = command(["docker", "compose", "--env-file", "/dev/null", "--project-name", "p01-config",
                       "-f", str(ROOT / relative), "config", "--no-env-resolution", "--format", "json"],
                      env=environment)
        service = json.loads(raw)["services"]["gateway"]
        ports = {(int(port["target"]), int(port["published"])) for port in service["ports"]}
        require((current_port, 8978) in ports, f"Compose HTTP port differs from the Docker template: {relative}")
        settings = {key: str(value) for key, value in service.get("environment", {}).items() if key.startswith("NG__")}
        check_settings(binary, template, output, settings)
        rows.append({"file": relative, "ports": sorted(ports), "settings_keys": sorted(settings)})
    return rows


def helm_document(name, overrides):
    """Ask the actual Helm chart renderer for one document and parse safe YAML."""
    raw = command(["helm", "template", "p01-config", str(ROOT / "deploy/helm/ng-gateway"),
                   "--show-only", f"templates/{name}.yaml", "--set",
                   "gateway.runtimeEnv.enabled=" + str(overrides).lower()])
    return json.loads(command(["ruby", "-r", "yaml", "-r", "json", "-e",
                               "print JSON.generate(YAML.safe_load(STDIN.read))"], input_bytes=raw))


def helm_chart(binary, output, template):
    """Check the default and runtime-overlay deployments against the real parser."""
    rows = []
    for overrides in (False, True):
        config = helm_document("configmap", overrides)
        deployment = helm_document("deployment", overrides)
        require((config["kind"], deployment["kind"]) == ("ConfigMap", "Deployment"), "Helm omitted a configuration resource")
        containers = deployment["spec"]["template"]["spec"]["containers"]
        gateway = [container for container in containers if container["name"] == "gateway"]
        require(len(gateway) == 1, "Helm must expose one Gateway container")
        container = gateway[0]
        name = config["metadata"]["name"]
        references = {source["configMapRef"]["name"] for source in container.get("envFrom", [])
                      if "configMapRef" in source}
        require(name in references, "Helm deployment selects a different runtime configuration")
        settings = {key: value for key, value in config["data"].items() if key.startswith("NG__")}
        require(settings and all(isinstance(value, str) for value in settings.values()),
                "Helm did not produce explicit string settings")
        for port in container["ports"]:
            key = {"http": "NG__WEB__PORT", "https": "NG__WEB__TLS__PORT"}.get(port["name"])
            if key in settings:
                require(int(settings[key]) == port["containerPort"], "Helm listener differs from its typed settings")
        check_settings(binary, template, output, settings)
        rows.append({"runtime_overrides": overrides, "settings_keys": sorted(settings), "configmap": name})
    return rows


def worker(output):
    """Build and validate without modifying the user's active configuration or services."""
    sources = [ROOT / name for name in (
        "Cargo.lock", "rust-toolchain.toml", "gateway.toml", DOCKER_CONFIG,
        "deploy/linux/resources/gateway.toml", "deploy/homebrew/resources/gateway.toml",
        "deploy/homebrew/scripts/gateway_config.rb", "deploy/homebrew/Formula/ng-gateway.rb.tmpl",
        "ng-gateway-bin/src/main.rs", "ng-gateway-bin/tests/config_check.rs", "ng-gateway-domain/src/settings.rs",
        *COMPOSE,
    )]
    sources.extend(path for path in (ROOT / "deploy/helm/ng-gateway").rglob("*")
                   if path.suffix in (".yaml", ".tpl") and path.is_file())
    paths = input_paths() | set(sources)
    inputs = workspace_inputs(output / "source-tree-before", paths)
    source_bindings = source_bindings_identity()
    receipt = BuildReceipt.load(output)
    executables, package_root = configuration_artifacts(output, receipt)
    before = {name: digest(path) for name, path in executables.items()}
    if receipt is None:
        identity = {
            "artifact_target": str(Path(os.environ["CARGO_TARGET_DIR"]).resolve(strict=True)),
            "scope": "gate_release_build", "source_sha256": source_identity(inputs),
            "cargo_lock_sha256": inputs["Cargo.lock"], "toolchain": toolchain(),
            "profile": "release", "feature_selection": "default",
            "cargo_events_sha256": digest(output / "cargo-artifacts.stdout"),
            "external_inputs": external_inputs(),
            "source_bindings_sha256": source_bindings,
        }
    else:
        identity = receipt.identity
        receipt.verify_executables({path: before[name] for name, path in executables.items()})
    tests = configuration_tests(output, executables, package_root)
    binary = executables[PACKAGE]
    template = ROOT / DOCKER_CONFIG
    compose = docker_compose(binary, output, template)
    helm = helm_chart(binary, output, template)
    require(before == {name: digest(path) for name, path in executables.items()}, "Gateway executable changed during verification")
    require(inputs == workspace_inputs(output / "source-tree-after", paths)
            and source_bindings == source_bindings_identity()
            and identity["external_inputs"] == external_inputs(),
            "Configuration inputs changed during verification")
    if receipt is not None:
        receipt.verify_executables({path: before[name] for name, path in executables.items()})
    items, missing = gate_source_items("config", {
        case: {"state": "PASSED", "artifact": str(executables[BUILD_TARGET]),
               "artifact_sha256": before[BUILD_TARGET]} for case in tests
    })
    report = {"phase": "P01", "scope": "deployed_configuration",
              "coverage": "incomplete" if missing else "complete",
              "tests": tests, "compose": compose, "helm": helm,
              "executables_sha256": {str(path): before[name] for name, path in executables.items()},
              "source_scope": "workspace_rust_and_cargo", "inputs_sha256": inputs,
              "build": identity,
              "source_items": items, "missing_source_scenarios": missing,
              "tools": {"python": sys.version.split()[0],
                        "docker_compose": command(["docker", "compose", "version", "--short"]).decode().strip(),
                        "helm": command(["helm", "version", "--short"]).decode().strip(),
                        "ruby": command(["ruby", "--version"]).decode().strip()}}
    with (output / "report.json").open("x") as stream:
        json.dump(report, stream, indent=2)
        stream.write("\n")
    require(not missing, f"Missing configuration source scenarios: {missing}")
    print(f"Validated {len(tests)} product tests, {len(compose)} Compose inputs and {len(helm)} Helm modes")


def main():
    """Use the repository's owned process runner and store its full terminal receipt."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--worker", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.worker:
        try:
            worker(args.worker)
        except (KeyError, OSError, TypeError, ValueError, RuntimeError, subprocess.SubprocessError) as failure:
            parser.exit(1, f"Configuration check failed: {failure}\n")
        return 0
    try:
        status, receipt = run_verifier(Path(__file__).resolve(), "config", timeout=WORKER_TIMEOUT_SECONDS)
    except (KeyError, OSError, ValueError, subprocess.SubprocessError) as failure:
        parser.exit(1, f"Configuration check failed: {failure}\n")
    if receipt is not None:
        print(f"Configuration receipts: {receipt}")
    return status


if __name__ == "__main__":
    sys.exit(main())
