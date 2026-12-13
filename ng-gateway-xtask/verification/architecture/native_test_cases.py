"""Run the declared native cases using the same current workspace Release."""

import fcntl
import json
import os
import subprocess
import sys
import tomllib
from collections import Counter
from contextlib import contextmanager
from pathlib import Path

from build_receipt import NATIVE_CARGO_EVENTS, RELEASE_ARTIFACTS, PROTOCOL_TESTS, build_events
from check import DIRECTORY, ROOT, digest, require
from execution import execute, save
from system.identity_template_proof import CASE as IDENTITY_TEMPLATE_CASE
from rust_cases import artifact_paths, cargo_binary_bindings, cargo_test_environment, current_packages, verify_case

sys.path.insert(0, str(PROTOCOL_TESTS))
from native_protocol_fixtures import held_puback, mosquitto, signed_material

MODBUS = {"NG_TEST_MODBUS_IMAGE": "ng-gateway-southward/modbus"}
OPCUA = "ng-gateway-northward/opcua-server"
IEC61850 = "ng-gateway-southward/iec61850"
MATERIAL_CASE = "southward::ingress::tests::native_driver::native_material::actual_iec61850_prepared_material_survives_same_image_installation"
PORTABLE_BUDGET = "separately_linked_budget_keeps_original_charge_and_refuses_closed_admission"
MQTT_CASES = {
    "northward::extension::tests::native_instance::actual_native_thingsboard_delivery_waits_for_original_puback",
    "northward::extension::tests::native_instance::actual_core_northward_app_records_only_the_native_puback_and_joins_shutdown",
}
PRODUCT_ROOTS = {"ng-gateway-southward": "southward", "ng-gateway-northward": "northward"}
CATALOGUE_ENV = "NG_GATEWAY_CURRENT_NATIVE_TESTS"
ALL_IMAGES = "all_product_images_admit_their_exact_c_factory_and_manifest"
MODBUS_COLLECTION_CASE = "southward::ingress::tests::native_driver::actual_core_southward_collector_owns_native_channel_and_transported_value"
MODBUS_ALLOCATOR_ENV = "NG_MEASURE_COLLECTION_IMAGE_TSV"
IMAGE_CASES = {
    "northward::extension::tests::native_instance::capability::actual_opcua_boot_capability_retains_original_public_certificate": {
        "NG_TEST_OPCUA_IMAGE": OPCUA,
    },
    MODBUS_COLLECTION_CASE: MODBUS,
    "southward::ingress::tests::native_driver::actual_modbus_lifecycle_joins_independent_tcp_peer": MODBUS,
    "southward::ingress::tests::native_driver::control_execution::actual_core_modbus_control_records_its_grant_before_the_write": MODBUS,
    "southward::ingress::tests::native_driver::native_material::actual_iec61850_preparation_quote_preserves_original_tls_policy": {
        "NG_TEST_IEC61850_IMAGE": IEC61850,
    },
    MATERIAL_CASE: {"NG_TEST_IEC61850_IMAGE": IEC61850},
    **{case: {"NG_TEST_THINGSBOARD_IMAGE": "ng-gateway-northward/thingsboard"} for case in MQTT_CASES},
    "modbus_conversion_retains_original_models_and_rejects_invalid_configuration": MODBUS,
    "factory_manifest_uses_original_definitions_and_host_storage": {
        "NG_TEST_OPCUA_SERVER_IMAGE": OPCUA,
        "NG_TEST_THINGSBOARD_IMAGE": "ng-gateway-northward/thingsboard",
    },
}


def native_cases_by_owner():
    registry = tomllib.loads((DIRECTORY / "architecture/native-cases.toml").read_text())
    fields = ("package", "target", "source", "case")
    available = {name: dict(zip(fields, row, strict=True)) for name, row in registry["cases"].items()}
    assignments = {}
    for owner in registry["boundary"]:
        require(owner["file"] not in assignments and owner["tests"], "Empty or repeated native owner")
        assignments[owner["file"]] = [available[key] for key in owner["tests"]]
    return assignments


def read(path):
    return json.loads(path.read_bytes())


def ref(path):
    return {"path": path.relative_to(ROOT).as_posix(), "sha256": digest(path)}


def selected_images(products, root, recorded):
    """Select current Cargo dynamic libraries from the original product package roots."""
    images = {}
    for event in products:
        if (event["reason"] != "compiler-artifact" or event["profile"]["test"]
                or "cdylib" not in event["target"]["crate_types"]):
            continue
        manifest = Path(event["manifest_path"])
        if not manifest.is_relative_to(ROOT):
            continue
        relative = manifest.relative_to(ROOT)
        if len(relative.parts) != 3 or relative.parts[0] not in PRODUCT_ROOTS or relative.name != "Cargo.toml":
            continue
        package = relative.parent.as_posix()
        for name in event["filenames"]:
            image = Path(name)
            if image.suffix not in {".so", ".dylib", ".dll"}:
                continue
            require(image.resolve(strict=True) == image and image.parent == root / "release"
                    and recorded.get(str(image)) == digest(image),
                    f"Native image differs from the current Release build: {package}")
            require(images.setdefault(package, image) == image, f"Repeated native image: {package}")
    return images


def case_runtime(name, images, build):
    """Bind each ignored test's actual image set to its existing fixture input."""
    if name == ALL_IMAGES:
        roles = [(PRODUCT_ROOTS[Path(package).parts[0]], file.stem.removeprefix("lib"), str(file))
                 for package, file in sorted(images.items())]
        counts = Counter(direction for direction, _, _ in roles)
        require(counts == {"southward": 10, "northward": 4},
                f"Expected 10 southward and 4 northward images, actual {dict(counts)}")
        return {"NG_TEST_ALL_NATIVE_IMAGES": json.dumps(roles)}, list(images.values())
    if name == PORTABLE_BUDGET:
        fixture = build.get("portable_budget", {})
        require("image" in fixture, fixture.get("detail", "Missing the independently built staging SDK budget image"))
        image = Path(fixture["image"])
        require(image.resolve(strict=True) == image and fixture["image_sha256"] == digest(image)
                and build["native_images_sha256"].get(str(image)) == fixture["image_sha256"],
                "The separately built staging SDK budget image changed")
        return {"NG_TEST_PORTABLE_BUDGET_IMAGE": str(image)}, [image]
    selected = IMAGE_CASES.get(name, {})
    missing = set(selected.values()) - images.keys()
    require(not missing, "Missing same-Release images: " + ", ".join(sorted(missing)))
    return {variable: str(images[package]) for variable, package in selected.items()}, [
        images[package] for package in selected.values()
    ]


@contextmanager
def protocol_fixture(name, folder, environment, material_owner):
    """Retire each independent peer or signed material owner before accepting the test."""
    if name in MQTT_CASES:
        with mosquitto(folder / "broker") as port, held_puback(folder, port) as inputs:
            yield {**environment, **inputs}
    elif name == MATERIAL_CASE:
        require(material_owner is not None, "Missing current IEC 61850 signed material producer executable")
        with signed_material(folder / "signed", material_owner, environment) as inputs:
            yield inputs
    else:
        yield environment


def retire_identity_fixture(runtime):
    """Remove only the empty, unlocked coordination file left by the owned runtime."""
    entries = list(runtime.iterdir())
    if not entries:
        return True
    cache = runtime / f"ng-gateway-native-images-{os.geteuid()}"
    lock = cache / "coordination.lock"
    if (entries != [cache] or cache.is_symlink() or not cache.is_dir()
            or list(cache.iterdir()) != [lock] or lock.is_symlink()
            or not lock.is_file() or lock.stat().st_size != 0):
        return False
    try:
        with lock.open("rb+") as file:
            fcntl.flock(file.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            lock.unlink()
            cache.rmdir()
    except OSError:
        return False
    return not any(runtime.iterdir())


def capture(build_path, output):
    """Keep witnessed cases and report the exact cases that still need a runtime."""
    build_ref = ref(build_path)
    build = read(build_path)
    events = build_path.with_name("cargo-artifacts.stdout")
    native_events = build_path.with_name(NATIVE_CARGO_EVENTS)
    evidence = {build_path: build_ref["sha256"], events: build["cargo_events_sha256"],
                native_events: build["native_cargo_events_sha256"]}
    require(all(digest(path) == expected for path, expected in evidence.items()),
            "The Release receipt or its Cargo event streams changed")
    products = build_events(events)
    programs = cargo_binary_bindings(products, build_path.with_name(RELEASE_ARTIFACTS))
    native_products = build_events(native_events)
    declarations = {}
    for row in native_cases_by_owner().values():
        for test in row:
            key = (test["package"], test["target"], test["case"])
            require(declarations.setdefault(key, test) == test, "Conflicting declarations for a native case")
    native_cases = set(declarations)
    qualifications = read(DIRECTORY / "fixture-cases.json")["architecture_rule_cases"]
    for row in qualifications:
        declaration = row["case"]
        key = (declaration["package"], declaration["target"], declaration["case"])
        require(declarations.setdefault(key, declaration) == declaration,
                "Conflicting source declarations for an architecture rule case")
    output.mkdir()
    cases = [{"package": package, "target": unit, "name": case, "id": f"{package}/{unit}/{case}"}
             for package, unit, case in declarations]
    selected = current_packages(output, cases)
    target = Path(build["target"])
    executables = artifact_paths(events, selected, target)
    roots = {}
    for row in products:
        if row["reason"] == "compiler-artifact" and row["profile"]["test"] and row.get("executable"):
            executable = Path(row["executable"])
            source = Path(row["target"]["src_path"])
            require(roots.setdefault(executable, source) == source, "Conflicting Cargo test target roots")
    for key, declaration in declarations.items():
        actual = roots.get(executables[key[:2]])
        expected = ROOT / declaration["source"]
        require(actual == expected,
                f"{key[0]}/{key[1]}/{key[2]} uses Cargo root {actual}; "
                f"the declaration names {expected}")
    images = selected_images(native_products, build_path.with_name(RELEASE_ARTIFACTS), build["native_images_sha256"])
    hashes = {file: digest(file) for file in executables.values()}
    material_producers = {Path(row["executable"]) for row in products if row["reason"] == "compiler-artifact"
                          and row["profile"]["test"] and row.get("executable")
                          and row["manifest_path"] == str(ROOT / IEC61850 / "Cargo.toml")
                          and row["target"]["name"] == "ng_driver_iec61850"}
    require(len(material_producers) <= 1, "Repeated IEC 61850 signed material producer")
    material_owner = next(iter(material_producers), None)
    if material_owner is not None:
        hashes[material_owner] = digest(material_owner)
    require(all(build["executables_sha256"][str(file)] == value for file, value in hashes.items()),
            "The current native test artifacts changed")
    results = []
    pending = {"native": [], "rule_qualification": []}
    passed = {"native": 0, "rule_qualification": 0}
    for number, (key, declaration) in enumerate(sorted(declarations.items()), 1):
        package, unit, name = key
        executable = executables[package, unit]
        folder = output / f"case-{number:02d}"
        folder.mkdir()
        args = [str(executable), name, "--exact", "--test-threads=1"]
        coordinate = {"package": package, "target": unit, "case": name}
        group = "native" if key in native_cases else "rule_qualification"
        terminal = None
        try:
            runtime, used_images = case_runtime(name, images, build)
            environment = cargo_test_environment(programs.get(selected[package, unit][0]["manifest_path"], {}))
            if used_images:
                environment = {key: value for key, value in environment.items()
                               if not key.startswith("NG_TEST_") and key != MODBUS_ALLOCATOR_ENV}
                environment.update(runtime)
                args.extend(("--ignored", "--show-output"))
            fixture_runtime = None
            if name == IDENTITY_TEMPLATE_CASE:
                fixture_runtime = folder / "fixture-runtime"
                fixture_runtime.mkdir()
                environment = {**environment, "TMPDIR": str(fixture_runtime),
                               "TEMP": str(fixture_runtime), "TMP": str(fixture_runtime)}
            with protocol_fixture(name, folder, environment, material_owner) as inputs:
                terminal = execute(args, folder, target, 120, separate_stderr=True, environment=inputs)
        except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as error:
            if terminal is None:
                pending[group].append({**coordinate, "detail": str(error)})
                continue
            terminal["protocol_fixture_error"] = str(error)
        if used_images:
            terminal["native_images"] = [ref(image) for image in used_images]
            require(all(artifact["sha256"] == build["native_images_sha256"][str(image)]
                        for image, artifact in zip(used_images, terminal["native_images"], strict=True)),
                    f"Native image changed during test {name}")
        if name == MODBUS_COLLECTION_CASE and terminal["state"] == "PASSED":
            output_bytes = (folder / "command.log").read_bytes()
            terminal["native_value_verified"] = b"OBSERVED_CORE_MODBUS_C_ABI\t" in output_bytes
        if fixture_runtime is not None:
            terminal["fixture_runtime_retired"] = (
                terminal["state"] == "PASSED" and retire_identity_fixture(fixture_runtime)
            )
        path = folder / "terminal.json"
        save(path, terminal)
        if (terminal["state"] == "PASSED" and terminal.get("fixture_runtime_retired", True)
                and terminal.get("native_value_verified", True)
                and not terminal.get("protocol_fixture_error")
                and verify_case(folder / "command.log", name)):
            passed[group] += 1
            results.append({"declaration": declaration, "witness": {
                "case": name, "terminal": ref(path), "executable": {"path": executable.relative_to(ROOT).as_posix(),
                                                                  "sha256": hashes[executable]},
                "build": build_ref,
            }})
        else:
            detail = ("Libtest exited zero without passing the exact case" if terminal["state"] == "PASSED"
                      else f"{terminal['state']}, exit {terminal['exit_code']}")
            if terminal.get("fixture_runtime_retired") is False:
                detail = "The identity template left an owned fixture directory"
            if not terminal.get("native_value_verified", True):
                detail = "The native Modbus case omitted its independent readback"
            if error := terminal.get("protocol_fixture_error"):
                detail = f"{terminal['state']}, exit {terminal['exit_code']}. {error}"
            pending[group].append({**coordinate, "detail": detail})
    require(all(digest(path) == expected for path, expected in (hashes | evidence).items()),
            "The current native test inputs changed during execution")
    catalogue = output / "native-tests.json"
    save(catalogue, {"schema_version": 1, "cargo_events": ref(events), "cases": results})
    return catalogue, {"passed": passed["native"], "pending": pending["native"],
                       "rule_qualification": {"passed": passed["rule_qualification"],
                                              "pending": pending["rule_qualification"]}}
