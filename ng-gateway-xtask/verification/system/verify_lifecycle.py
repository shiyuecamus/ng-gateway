#!/usr/bin/env python3.13
"""Run Phase-03 qualification on the current host, plugins and selected UI source."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys

DIRECTORY = Path(__file__).resolve().parent
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from build_receipt import workspace_inputs
from check import ROOT, digest, require, unique_object
from execution import run_recorded, run_verifier
from performance.observe_delivery import THINGSBOARD
from performance.observe_zero_rules import BUILD_TIMEOUT_SECONDS, MODBUS_IMAGE, build, verify_build
from rust_cases import WORKER_TIMEOUT, run_cases, write_report

CASES = DIRECTORY / "lifecycle-cases.json"
PLAN = ROOT / "docs/architecture-refactor/phases/phase-03-application-and-lifecycle.md"
NATIVE_JOURNEY = ROOT / "ng-gateway-xtask/tests/native_artifact_installation.py"
SYSTEMD_JOURNEY = ROOT / "ng-gateway-xtask/tests/process_systemd.py"
SYSTEMD_UNIT = ROOT / "deploy/linux/systemd/ng-gateway.service"
NATIVE_INSTALLATION_TIMEOUT = 600
NATIVE_PROFILE_TIMEOUT = 180
NATIVE_MEMORY_PROFILES = (64, 512)
REQUIRED = {
    "publication", "management", "process-deadline", "http-startup", "cpu-admission",
    "installation-ownership", "session-retirement", "startup-rollback", "supervision",
    "watchdog", "forwarding-watermark", "writer-recovery", "native-installation",
    "operator-diagnostics",
}


def native_journey(directory, inputs):
    """Exercise current cdylibs, interrupted registration and resident resource limits."""
    environment = {**os.environ, "CARGO_TARGET_DIR": str(Path(os.environ["CARGO_TARGET_DIR"]).resolve())}
    compiled = directory / "native-installation-build"
    images = {"image": MODBUS_IMAGE, "thingsboard": THINGSBOARD}
    artifacts, profile = build(compiled, ROOT, environment, features=(), additional_images={"thingsboard": THINGSBOARD})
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
    require(verify_build(compiled, ROOT, Path(environment["CARGO_TARGET_DIR"]), (), images, artifacts) == profile,
            "Native system build provenance changed")
    required = {ROOT / name for name, sha in inputs.items() if sha is not None}
    require(workspace_inputs(directory / "source-tree-after-native", required) == inputs,
            "The source changed during real native installation")
    return {"receipt": str(result), "sha256": digest(result), "products": artifacts,
            "authorization_storage": authorization,
            "resource_profiles": resource_profiles,
            "cargo_events_sha256": digest(compiled / "cargo.jsonl")}


def system(directory):
    registry = json.loads(CASES.read_bytes(), object_pairs_hook=unique_object)
    require(set(registry) == REQUIRED, "System scenario groups differ from the Phase-03 obligations")
    by_target = {}
    for group, entries in registry.items():
        for case in entries:
            key = (case["package"], case["target"], case["name"])
            existing = by_target.get(key)
            if existing is None:
                by_target[key] = {**case, "groups": [group], "id": f"{case['package']}-{case['name'].split('::')[-1].replace('_','-')}"}
            else:
                require(existing["source"] == case["source"] and group not in existing["groups"],
                        f"Conflicting or duplicated obligation for {key}")
                existing["groups"].append(group)
    cases = list(by_target.values())
    require(cases and len({row["id"] for row in cases}) == len(cases), "Empty or ambiguous system cases")
    report = run_cases(directory, "system", cases,
                       {CASES, PLAN, NATIVE_JOURNEY, SYSTEMD_JOURNEY, SYSTEMD_UNIT, Path(__file__).resolve()},
                       all_features=False, phase="P03")
    remaining = [name for name, entries in registry.items() if not entries]
    remaining.extend(row["id"] for row in report["cases"] if row["state"] != "PASSED")
    try:
        report["native_installation"] = native_journey(directory, report["inputs_sha256"])
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        remaining.append(f"native-installation: {error}")
    report.update(coverage="incomplete" if remaining else "complete", remaining=remaining)
    write_report(directory, report)
    print(f"Phase-03 system: {report['passed']}/{len(cases)} executed cases passed; open: {', '.join(remaining)}")
    return int(bool(remaining))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--worker", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    # Reuse the single workspace target. See verification/build-artifacts.md.
    os.environ.setdefault("CARGO_TARGET_DIR", str(ROOT / "target"))
    try:
        if args.worker:
            return system(args.worker)
        limit = (WORKER_TIMEOUT + BUILD_TIMEOUT_SECONDS + NATIVE_INSTALLATION_TIMEOUT
                 + len(NATIVE_MEMORY_PROFILES) * NATIVE_PROFILE_TIMEOUT)
        status, _ = run_verifier(Path(__file__).resolve(), "phase-three-system", timeout=limit)
        return status
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as cause:
        parser.exit(1, f"Lifecycle system verification failed: {cause}\n")


if __name__ == "__main__":
    sys.exit(main())
