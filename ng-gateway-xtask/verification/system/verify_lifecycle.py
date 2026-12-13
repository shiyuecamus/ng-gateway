#!/usr/bin/env python3.13
"""Run lifecycle qualification on the current host, plugins and selected UI source."""
import argparse
import json
import os
import re
from pathlib import Path
import subprocess
import sys

DIRECTORY = Path(__file__).resolve().parent
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from build_receipt import workspace_inputs
from catalogue import REGISTRY, catalogue
from check import ROOT, digest, require, unique_object
from checkout import checkout_identity
from execution import run_recorded, run_verifier
from performance.observe_delivery import THINGSBOARD
from performance.observe_zero_rules import BUILD_TIMEOUT_SECONDS, MODBUS_IMAGE, build, verify_build
from release.identity import VERSION
from release.public_release import frozen_commit
from rust_cases import WORKER_TIMEOUT, run_cases, write_report

NATIVE_JOURNEY = ROOT / "ng-gateway-xtask/tests/native_artifact_installation.py"
ABORT_JOURNEY = ROOT / "ng-gateway-xtask/tests/process_release_abort.py"
SYSTEMD_JOURNEY = ROOT / "ng-gateway-xtask/tests/process_systemd.py"
SYSTEMD_UNIT = ROOT / "deploy/linux/systemd/ng-gateway.service"
NATIVE_INSTALLATION_TIMEOUT = 600
NATIVE_PROFILE_TIMEOUT = 180
NATIVE_MEMORY_PROFILES = (64, 512)
SERVICE_BUILD_TIMEOUT = 7200
SERVICE_CASES = ("lifecycle", "watchdog", "startup-deadline", "shutdown-deadline")


def native_journey(directory, inputs):
    """Exercise current cdylibs, interrupted registration and resident resource limits."""
    environment = {**os.environ, "CARGO_TARGET_DIR": str(Path(os.environ["CARGO_TARGET_DIR"]).resolve())}
    compiled = directory / "native-installation-build"
    images = {"image": MODBUS_IMAGE, "thingsboard": THINGSBOARD}
    artifacts, profile = build(compiled, ROOT, environment, features=(), instrument=False, additional_images={"thingsboard": THINGSBOARD})
    require(all(not unit["features"] for unit in profile.values()),
            "The native lifecycle system case requires ordinary product artifacts")
    products = {item["path"]: item["sha256"] for item in artifacts.values()}
    command = [sys.executable, "-B", str(NATIVE_JOURNEY),
               "--host", artifacts["host"]["path"], "--driver", artifacts["image"]["path"],
               "--plugin", artifacts["thingsboard"]["path"]]

    def run_case(name, timeout, *options):
        result = directory / f"{name}.json"
        status, _ = run_recorded([*command, "--output", str(result),
                                  "--work-directory", str(directory / f"{name}-runtime"), *options],
                                 directory / name, timeout=timeout)
        require(status == 0, f"The real native System case failed: {name} (exit {status})")
        recorded = json.loads(result.read_bytes(), object_pairs_hook=unique_object)
        require(recorded["products"] == products, f"The installed artifacts changed during {name}")
        return result, recorded

    result, recorded = run_case("native-installation", NATIVE_INSTALLATION_TIMEOUT)
    require(recorded["registrations"].keys() == {"plugin", "driver"} and
            all(row["reopened_and_removed"] and row["duplicate_http"] == 409 for row in recorded["registrations"].values()),
            "Native system receipt did not close both issued artifacts")
    crash = recorded["registrations"]["driver"]["interrupted_submission"]
    require(crash["phase"] == "submitting" and crash["exit_signal"] == "SIGKILL" and crash["retained_after_restart"]
            and crash["reissued"] is False, "The original unconfirmed native operation was not recovered")
    authorization = recorded["authorization_storage"]
    require(authorization["case"] == "installed-authorization-storage-recovers"
            and authorization["before_http"] == authorization["identity_during_fault_http"] == authorization["restored_http"] == 200
            and authorization["failure_http"] == 503 and authorization["sqlite_error"] == "invalid_policy_text"
            and authorization["same_catalogue"] is True
            and authorization["restored_policy_revision"] > authorization["policy_revision"]
            and authorization["policy_revision"] > 0 and authorization["database_inode"] > 0,
            "The original authorization storage failure or recovery was not observed")

    resource_profiles = []
    for mib in NATIVE_MEMORY_PROFILES:
        profile_path, captured = run_case(f"native-resources-{mib}mib", NATIVE_PROFILE_TIMEOUT,
                                          "--managed-mib", str(mib))
        admission = captured["runtime_admission"]
        require(admission["managed_mib"] == mib and admission["profiles_exited_cleanly"] == 2
                and admission["capacity_refusal"]["status"] == 503
                and int(admission["overlap"]["http"]["requests"]["used"]) >= 2,
                f"Native resource profile {mib} MiB has incomplete admission or process evidence")
        resource_profiles.append({"managed_mib": mib, "receipt": str(profile_path), "sha256": digest(profile_path)})
    require(verify_build(compiled, ROOT, Path(environment["CARGO_TARGET_DIR"]), (), images, artifacts, instrument=False) == profile,
            "Native system build provenance changed")
    required = {ROOT / name for name, sha in inputs.items() if sha is not None}
    require(workspace_inputs(directory / "source-tree-after-native", required) == inputs,
            "The source changed during real native installation")
    return {"receipt": str(result), "sha256": digest(result), "products": artifacts,
            "authorization_storage": authorization,
            "resource_profiles": resource_profiles,
            "cargo_events_sha256": digest(compiled / "cargo.jsonl")}


def process_recovery(directory, host, validator):
    """Exercise interruption using a dedicated panic=abort executable, never the shipping binary."""
    command = ["cargo", "rustc", "--locked", "--profile", "fault-injection", "-p", "ng-gateway-bin",
               "--bin", "ng-gateway-bin", "--message-format=json-render-diagnostics", "--", "--cfg", "ng_abort_test"]
    status, events = run_recorded(command, directory / "fault-build", timeout=BUILD_TIMEOUT_SECONDS)
    require(status == 0, "Could not build the isolated panic executable")
    from build_receipt import build_events

    binaries = [Path(event["executable"]) for event in build_events(events)
                if event.get("reason") == "compiler-artifact" and event.get("executable")
                and event["target"]["name"] == "ng-gateway-bin" and not event["profile"]["test"]]
    fault, = binaries
    require(fault == Path(os.environ["CARGO_TARGET_DIR"]) / "fault-injection" / "ng-gateway-bin"
            and fault.resolve(strict=True) == fault, "Unexpected fault executable")
    work = directory / "abort-recovery"
    status, _ = run_recorded([sys.executable, "-B", str(ABORT_JOURNEY), "--host", str(host),
                              "--fault", str(fault), "--validator", str(validator), "--output", str(work)],
                             directory / "release-abort", timeout=240)
    require(status == 0, "Release abort and same-database recovery failed")
    record = json.loads((work / "terminal.json").read_bytes(), object_pairs_hook=unique_object)
    require(record["exit_code"] == 0 and record["aborted"]["executable_sha256"] == digest(fault)
            and record["original"]["executable_sha256"] == record["recovered"]["executable_sha256"] == digest(host),
            "Abort recovery used a different binary")
    return record


def guest_release(directory, machine):
    """Build the ordinary Linux host and validator from this exact frozen product and UI pair."""
    require(sys.platform == "darwin" and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,62}", machine),
            "A named local OrbStack machine requires macOS")
    command = ["orbctl", "run", "-m", machine]
    status, identity = run_recorded([*command, "uname", "-sm"], directory / "service-platform", timeout=30)
    architecture = {"Linux aarch64": "arm64", "Linux x86_64": "amd64"}.get(identity.read_text().strip())
    require(status == 0 and architecture, "The service machine is not a supported Linux target")
    status, _ = run_recorded([*command, "systemctl", "--user", "show", "--property=Version", "--value"],
                             directory / "service-manager", timeout=30)
    require(status == 0, "Linux user service manager required for service qualification")
    revision = frozen_commit()
    ui = subprocess.check_output(["git", "rev-parse", f"{revision}:ng-gateway-ui"], cwd=ROOT, text=True).strip()
    source, output = directory / "linux-source", directory / "linux-image"
    for root, commit, dest in ((ROOT, revision, source), (ROOT / "ng-gateway-ui", ui, source / "ng-gateway-ui")):
        dest.mkdir(exist_ok=True, parents=True)
        archive = directory / (root.name + ".tar")
        subprocess.run(["git", "--no-replace-objects", "archive", "--format=tar", "--output", str(archive), commit],
                       cwd=root, check=True, timeout=120)
        subprocess.run(["tar", "-xf", str(archive), "-C", str(dest)], check=True, timeout=180)
        archive.unlink()
    status, _ = run_recorded([
        "docker", "buildx", "build", "--platform", f"linux/{architecture}", "--target", "sdk-reference",
        "--build-arg", "CARGO_BUILD_JOBS=2", "--build-arg", f"SDK_VERSION={VERSION}",
        "-f", str(source / "deploy/docker/gateway.Dockerfile"), "--output", f"type=local,dest={output}", str(source),
    ], directory / "linux-build", timeout=SERVICE_BUILD_TIMEOUT)
    require(status == 0 and frozen_commit() == revision, "Could not bind the Linux host to the frozen checkout")
    return [*command, "python3"], output / "app/bin/ng-gateway-bin", output / "app/libexec/xmllint"


def service_manager(directory, host, validator, machine):
    if machine is None:
        require(sys.platform == "linux", "A Linux user manager is required locally or via --systemd-machine")
        command = [sys.executable]
    else:
        command, host, validator = guest_release(directory, machine)
    expected = {"host_sha256": digest(host), "unit_sha256": digest(SYSTEMD_UNIT), "validator_sha256": digest(validator)}
    evidence = {}
    for name in SERVICE_CASES:
        output = directory / f"{name}.json"
        status, _ = run_recorded([*command, "-B", str(SYSTEMD_JOURNEY), "--host", str(host),
                                  "--unit", str(SYSTEMD_UNIT), "--validator", str(validator),
                                  "--case", name, "--output", str(output)], directory / name, timeout=420)
        require(status == 0, f"systemd {name} failed")
        result = json.loads(output.read_bytes(), object_pairs_hook=unique_object)
        require(result["case"] == name and result["manager"]
                and all(result[key] == value for key, value in expected.items()),
                f"Unbound systemd result for {name}")
        evidence[name] = {"sha256": digest(output), "manager": result["manager"]}
    require(digest(host) == expected["host_sha256"] and digest(validator) == expected["validator_sha256"],
            "The Linux service artifacts changed during recovery")
    return {**expected, "cases": evidence, "execution": "linux-guest" if machine else "local"}


def process_results(report):
    """Keep binary identities and process exits without copying raw SQLite readbacks or private paths."""
    verified = {}
    if native := report.get("native_installation"):
        verified["native_installation"] = {
            "sha256": native["sha256"],
            "products": {role: item["sha256"] for role, item in native["products"].items()},
            "profiles": [{key: row[key] for key in ("managed_mib", "sha256")} for row in native["resource_profiles"]],
        }
    if abort := report.get("abort_recovery"):
        verified["abort_recovery"] = {
            "db_inode": abort["db_inode"],
            "validator_sha256": abort["validator_sha256"],
            "processes": {role: {key: abort[role][key] for key in ("exit", "executable_sha256")}
                          for role in ("original", "aborted", "recovered")},
        }
    if manager := report.get("systemd"):
        verified["systemd"] = manager
    return {"verified": verified}


def system(directory, machine):
    checkout = checkout_identity()
    cases = catalogue("lifecycle")
    report = run_cases(directory, "system", cases,
                       {REGISTRY, NATIVE_JOURNEY, ABORT_JOURNEY, SYSTEMD_JOURNEY, SYSTEMD_UNIT, Path(__file__).resolve()},
                       all_features=False, suite="lifecycle")
    remaining = []
    remaining.extend(row["id"] for row in report["cases"] if row["state"] != "PASSED")
    try:
        report["native_installation"] = native_journey(directory, report["inputs_sha256"])
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        remaining.append(f"native-installation: {error}")
    if "native_installation" in report:
        product = report["native_installation"]["products"]["host"]
        host = Path(product["path"])
        for name, run, extra in (("abort_recovery", process_recovery, ()), ("systemd", service_manager, (machine,))):
            try:
                validator = Path(os.environ["NG__GENERAL__ENGINEERING__VALIDATOR_PATH"]).resolve(strict=True)
                report[name] = run(directory, host, validator, *extra)
            except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
                remaining.append(f"{name}: {error}")
        require(digest(host) == product["sha256"], "Lifecycle host changed during process verification")
        inputs = report["inputs_sha256"]
        required = {ROOT / name for name, sha in inputs.items() if sha is not None}
        require(workspace_inputs(directory / "after-recovery", required) == inputs, "Recovery inputs changed")
    require(checkout == checkout_identity(), "Source inputs changed during lifecycle qualification")
    report.update(checkout=checkout, component_passed=report["passed"], external=process_results(report),
                  coverage="incomplete" if remaining else "complete", remaining=remaining)
    write_report(directory, report)
    print(f"lifecycle system: {report['passed']}/{len(cases)} executed cases passed; open: {', '.join(remaining)}")
    return int(bool(remaining))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--worker", type=Path, help=argparse.SUPPRESS)
    parser.add_argument("--systemd-machine")
    args = parser.parse_args()
    # Reuse the single workspace target. See docs/architecture/build-artifacts.md.
    os.environ.setdefault("CARGO_TARGET_DIR", str(ROOT / "target"))
    try:
        if args.worker:
            return system(args.worker, args.systemd_machine)
        limit = (WORKER_TIMEOUT + 2 * BUILD_TIMEOUT_SECONDS + 1920 + NATIVE_INSTALLATION_TIMEOUT
                 + len(NATIVE_MEMORY_PROFILES) * NATIVE_PROFILE_TIMEOUT)
        selection = ()
        if args.systemd_machine is not None:
            limit += SERVICE_BUILD_TIMEOUT + 720
            selection = ("--systemd-machine", args.systemd_machine)
        status, _ = run_verifier(Path(__file__).resolve(), "lifecycle-system", timeout=limit, worker_args=selection)
        return status
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as cause:
        parser.exit(1, f"Lifecycle system verification failed: {cause}\n")


if __name__ == "__main__":
    sys.exit(main())
