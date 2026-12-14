"""Source-bound qualification of native acquisition, broker and browser paths."""
from contextlib import contextmanager, nullcontext
import json
import os
import re
from pathlib import Path
import shutil
import socket
import subprocess
import sys
from tempfile import TemporaryDirectory
import time
import tomllib
from uuid import uuid4

from build_receipt import PROTOCOL_TESTS
from evidence import evaluate, ROOT, digest, require
from execution import execute
from performance.kafka_peer import kafka_peer
from catalogue import VERSION
from release.sdk_staging import exercise
from system.mapped_coalescence import qualify as qualify_mapped_coalescence

sys.path.insert(0, str(PROTOCOL_TESTS))
from native_protocol_fixtures import held_puback, mosquitto

PULSAR = "apachepulsar/pulsar@sha256:c30ad1646e00b2a7c9e89de949a91b6506afc5f1bd3f402a23eefc46990def88"
MOSQUITTO = "eclipse-mosquitto@sha256:fa12172a051310efe5bcb7a6a11b77bd5faacb82cbacd7742aa758bf024fd8e4"
TARGET = ROOT / "target"
UI = ROOT / "ng-gateway-ui"
APP = UI / "apps/web-antd"
FIXTURES = PROTOCOL_TESTS / "fixtures/policy/AR005/sdk_installation"


def command(argv, log, *, cwd=ROOT, env=None, timeout=1800):
    with log.open("xb") as stdout, log.with_suffix(".stderr").open("xb") as stderr:
        result = subprocess.run(argv, cwd=cwd, env={**os.environ, **(env or {}), "CARGO_BUILD_JOBS": "2"},
                                stdout=stdout, stderr=stderr, timeout=timeout)
    if result.returncode:
        with log.with_suffix(".stderr").open("rb") as stream:
            stream.seek(max(0, stream.seek(0, 2) - 2000))
            detail = stream.read().decode(errors="replace").strip()
        if not detail:
            with log.open("rb") as stream:
                stream.seek(max(0, stream.seek(0, 2) - 4096))
                lines = stream.read().decode(errors="replace").splitlines()
            detail = next((line[:1000] for line in lines if line.startswith(("Error:", "assertion ", "thread "))), "")
        raise ValueError(f"{log.name}: exit {result.returncode}: {detail}")
    return log


def cohort(work):
    command(["pnpm", "run", "build:antd"], work / "build-ui.stdout", cwd=UI)
    dest = work / "cohort"
    command(["cargo", "xtask", "build", "--profile", "release", "--no-deploy",
             "--ui-dist-dir", "ng-gateway-ui/apps/web-antd/dist", "--ui-out-dir", "target/e2e-ui",
             "--cohort-path-file", str(dest), "--", "--locked", "--offline", "-j", "2"], work / "build-host.stdout",
            timeout=7200)
    directory = Path(dest.read_text().strip()).resolve(strict=True)
    files = {path.name: digest(path) for path in directory.iterdir() if path.is_file()}
    evaluate("cohort", files=files)
    return directory, files


def executable(env_name, default):
    path = Path(os.environ.get(env_name, default)).absolute()
    require(path.is_file() and os.access(path, os.X_OK), f"Missing executable for {env_name}: {path}")
    return str(path)


def tools_environment():
    refs = TARGET / "reference-peers"
    validator = TARGET / "xsd-validator" / ("aarch64-apple-darwin" if sys.platform == "darwin" and
                os.uname().machine == "arm64" else subprocess.check_output(["rustc", "-vV"], text=True).split("host: ")[1].splitlines()[0]) / "xmllint"
    return {"NG__GENERAL__ENGINEERING__VALIDATOR_PATH": executable("NG__GENERAL__ENGINEERING__VALIDATOR_PATH", validator),
            "NG_GATEWAY_MODBUS_REFERENCE_PEER": executable("NG_GATEWAY_MODBUS_REFERENCE_PEER", refs / "libmodbus-3.2.0-peer")}


def external_consumer(role, work):
    """Compile an external fixture against this checkout in the single local Cargo cache."""
    project = work / role
    shutil.copytree(FIXTURES / role, project)
    manifest = project / "Cargo.toml"
    text = manifest.read_text()
    for name in ("ng-gateway-sdk", "ng-gateway-models"):
        version = f'={VERSION}'
        text = text.replace(f'{name} = "{version}"', f'{name} = {{ version = "{version}", path = {json.dumps(str(ROOT / name))} }}')
    patches = tomllib.loads((ROOT / "Cargo.toml").read_text())["patch"]["crates-io"]
    text += "\n[patch.crates-io]\n" + "".join(
        f"{name} = {{ path = {json.dumps(str(ROOT / config['path']))} }}\n" for name, config in patches.items()
    )
    manifest.write_text(text)
    # Keep the already selected registry packages (including subsequently yanked versions).
    shutil.copyfile(ROOT / "Cargo.lock", project / "Cargo.lock")
    command(["cargo", "metadata", "--offline", "--format-version=1", "--manifest-path", str(manifest)],
            work / f"resolve-{role}.stdout", env={"CARGO_TARGET_DIR": str(TARGET)})
    locked = {(p["name"], p["version"], p.get("checksum")) for p in tomllib.loads((ROOT / "Cargo.lock").read_text())["package"]}
    resolved = tomllib.loads((project / "Cargo.lock").read_text())["package"]
    require(all((p["name"], p["version"], p.get("checksum")) in locked for p in resolved if "source" in p),
            f"{role} selected new registry inputs")
    log = command(["cargo", "build", "--locked", "--offline", "--release", "--manifest-path", str(manifest), "-j", "2",
                   "--message-format=json-render-diagnostics"], work / f"build-{role}.stdout",
                  env={"CARGO_TARGET_DIR": str(TARGET)}, timeout=3600)
    artifacts = [Path(f) for line in log.read_text().splitlines() if line.startswith("{")
                 for row in [json.loads(line)] if row.get("reason") == "compiler-artifact" and
                 row.get("manifest_path") == str(manifest)
                 for f in row["filenames"] if Path(f).suffix in (".so", ".dylib")]
    require(len(artifacts) == 1, f"Missing {role} external dynamic library")
    return artifacts[0].resolve(strict=True)


def scopes(work, host, env):
    driver = external_consumer("southward", work)
    plugin = external_consumer("northward", work)
    return exercise(work / "scope-gateway", host / "ng-gateway-bin", driver, plugin,
                    Path(env["NG_GATEWAY_MODBUS_REFERENCE_PEER"]), Path(env["NG__GENERAL__ENGINEERING__VALIDATOR_PATH"]), MOSQUITTO)


@contextmanager
def pulsar_peer():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    owner = "ng-delivery-pulsar-" + uuid4().hex
    argv = ["docker", "create", "--name", owner, "--label", "io.ng-gateway.time-fixture=timestamp-semantics",
            "--memory", "2g", "--cpus", "2", "-p", f"127.0.0.1:{port}:{port}",
            "-e", "PULSAR_MEM=-Xms256m -Xmx768m -XX:MaxDirectMemorySize=512m",
            "-e", f"PULSAR_PREFIX_brokerServicePort={port}", "-e", "PULSAR_PREFIX_advertisedAddress=127.0.0.1",
            "--health-cmd", "curl -fsS http://127.0.0.1:8080/admin/v2/brokers/health",
            "--health-interval", "3s", "--health-retries", "40", PULSAR, "bash", "-ec",
            "bin/apply-config-from-env.py conf/standalone.conf && exec bin/pulsar standalone --no-functions-worker --no-stream-storage"]
    container = subprocess.check_output(argv, text=True, timeout=180).strip()
    try:
        subprocess.run(["docker", "start", container], check=True, stdout=subprocess.DEVNULL, timeout=30)
        deadline = time.monotonic() + 120
        while subprocess.check_output(["docker", "inspect", "--format", "{{.State.Health.Status}}", container],
                                      text=True, timeout=15).strip() != "healthy":
            require(time.monotonic() < deadline, "Owned Pulsar broker did not reach ready state")
            time.sleep(1)
        yield container, f"pulsar://127.0.0.1:{port}"
    finally:
        subprocess.run(["docker", "rm", "--force", "--volumes", container], check=True, stdout=subprocess.DEVNULL, timeout=30)


class BrowserFailure(ValueError):
    """Retain only bounded failure facts that are safe to copy out of the browser workspace."""

    def __init__(self, terminal, path, details):
        self.summary = {key: terminal[key] for key in ("state", "exit_code", "environment_stop", "external_signal",
                                                        "runner_error", "cleanup_error", "elapsed_seconds")}
        self.summary.update(command=terminal["argv"], stdout_sha256=terminal["log"]["sha256"])
        if path.is_file() and path.stat().st_size <= 64 * 1024 * 1024:
            try:
                report = json.loads(path.read_bytes())
                self.summary.update(stats=report["stats"], report_sha256=digest(path))
                pending = list(report["suites"])
                failed = []
                while pending:
                    suite = pending.pop()
                    pending.extend(suite.get("suites", []))
                    for spec in suite.get("specs", []):
                        if not spec["ok"]:
                            failed.append({"file": spec["file"], "line": spec["line"]})
                self.summary["failed_specs"] = failed
            except (OSError, ValueError, TypeError, KeyError) as failure:
                self.summary["readback_error"] = type(failure).__name__
        missing = re.search(r"ModuleNotFoundError: No module named '[\w.]+'", details)
        self.summary["diagnostic"] = (missing.group() if missing else terminal["runner_error"] or
                                      terminal["environment_stop"] or "Browser process failed")
        super().__init__(f"{terminal['state']} (exit {terminal['exit_code']}): {details}")


def run_playwright(env, *, expected, timeout, file=None, pattern=None):
    """Run the pinned headless shell in a private process group and disposable filesystem."""
    with TemporaryDirectory(prefix="ng-pw-") as scratch:
        directory = Path(scratch).resolve()
        outcome = directory / "report.json"
        argv = ["pnpm", "exec", "playwright", "test", "--reporter=list,json",
                "--output", str(directory / "results")]
        if file:
            argv.append(f"tests/e2e/{file}")
        if pattern:
            argv.extend(["--grep", pattern])
        local = {**os.environ, **env, "PLAYWRIGHT_JSON_OUTPUT_FILE": str(outcome),
                 "TMPDIR": str(directory), "TEMP": str(directory), "TMP": str(directory)}
        # Compatibility runs are separate from release qualification. Keep the binary cache.
        for key in ("NG_PLAYWRIGHT_CHANNEL", "PWDEBUG", "PW_TEST_CONNECT_WS_ENDPOINT", "PW_TEST_REUSE_CONTEXT"):
            local.pop(key, None)
        inventory = directory / "discovery"
        if expected == 90:
            inventory.mkdir()
            listing = execute([*argv, "--list"], inventory, TARGET, 90, cwd=APP,
                              environment={**local, "PLAYWRIGHT_JSON_OUTPUT_FILE": str(inventory / "journeys.json")})
            if listing["state"] == "INTERRUPTED":
                raise SystemExit(128 + listing["external_signal"])
            if listing["state"] != "PASSED":
                raise BrowserFailure(listing, inventory / "journeys.json", "Playwright discovery failed")
        terminal = execute(argv, directory, TARGET, timeout, cwd=APP, environment=local,
                           progress=sys.stdout.buffer if file is None else None)
        if terminal["state"] == "INTERRUPTED":
            raise SystemExit(128 + terminal["external_signal"])
        if terminal["state"] != "PASSED":
            with (directory / "command.log").open("rb") as stream:
                stream.seek(max(0, stream.seek(0, 2) - 4096))
                detail = stream.read().decode(errors="replace").strip()
            raise BrowserFailure(terminal, outcome, detail)
        proof = evaluate("browser", path=str(outcome), expected=expected, inventory=str(inventory / "journeys.json"))
        report = json.loads(outcome.read_bytes())
        return terminal, proof, report


def browser(host, env, file, expected, *, pattern=None):
    _, proof, _ = run_playwright({**env, "NG_TEST_NATIVE_ARTIFACT_DIR": str(host)},
                                 expected=expected, timeout=1200, file=file, pattern=pattern)
    return {**proof, "fixture_sha256": digest(APP / "tests/e2e" / file)}


def monitored_browser(host, env):
    peer = executable("NG_IEC104_REFERENCE_PEER_BIN", TARGET / "reference-peers/iec104-reference_peer")
    return browser(host, {**env, "NG_IEC104_REFERENCE_PEER_BIN": peer}, "monitor-delta-recovery.spec.ts", 3)


def broker_browser(host, env):
    refs = TARGET / "reference-peers"
    python = executable("NG_TIME_BROKER_PYTHON", refs / "python/bin/python")
    modbus = executable("NG_MODBUS_REFERENCE_PEER", refs / "modbus-driver-peer")
    with kafka_peer(restartable=True) as (kafka, bootstrap, image), pulsar_peer() as (pulsar, url):
        result = browser(host, {**env, "NG_TIME_BROKER_PYTHON": python, "NG_TIME_OPCUA_PYTHON": python,
                         "NG_MODBUS_REFERENCE_PEER": modbus, "NG_TIME_KAFKA_CONTAINER": kafka,
                         "NG_TIME_KAFKA_BOOTSTRAP": bootstrap, "NG_TIME_PULSAR_CONTAINER": pulsar,
                         "NG_TIME_PULSAR_URL": url}, "time-semantics.spec.ts", 1, pattern="native modbus")
        return {**result, "kafka_image": image, "pulsar_image": PULSAR, "modbus_peer_sha256": digest(Path(modbus))}


@contextmanager
def mms_server(work, executable_path):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    output = work / "mms-peer.stdout"
    with output.open("xb") as log:
        process = subprocess.Popen([executable_path, "server", str(port)], stdout=log, stderr=subprocess.STDOUT)
        try:
            deadline = time.monotonic() + 15
            while True:
                with output.open("rb") as stream:
                    if b"READY" in stream.read(8192).splitlines():
                        break
                require(process.poll() is None and time.monotonic() < deadline, "libIEC61850 peer failed to start")
                time.sleep(0.05)
            yield {"NG_IEC61850_PEER_ADDR": f"127.0.0.1:{port}"}
        finally:
            if process.poll() is None:
                process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5)


def acquisition(work, env, components):
    """Qualify every shipped southward driver against its actual independent application."""
    drivers, refs = ROOT / "ng-gateway-southward", TARGET / "reference-peers"
    # Cargo libtests bind this run's sources and test target. Simulator processes use private
    # loopback endpoints or socket pairs and are always retired by the owning test.
    cases = [
        ("modbus", "reference_peer", "native_tcp_rtu_all_read_write_services_orders_aliases_complete_fields_and_stop",
         "NG_MODBUS_REFERENCE_PEER", refs / "modbus-driver-peer"),
        ("iec104", "reference_peer", "independent_lib60870_starts_transfers_and_closes_owned_runtime",
         "NG_IEC104_REFERENCE_PEER_BIN", refs / "iec104-reference_peer"),
        ("dnp3", "reference_peer", "independent_cpp_reports_aliases_sbo_direct_control_and_real_stop",
         "NG_DNP3_REFERENCE_PEER", refs / "opendnp3-peer"),
        ("ethernet-ip", "reference_peer", "independent_native_scalar_formats_and_direct_refusal_without_replay",
         "NG_EIP_REFERENCE_PEER", refs / "cip-counted-peer"),
        ("cjt188", "reference_peer", "profiles_collect_aliases_or_fail_complete_record_without_false_quality_and_stop_joins_tcp",
         "NG_CJT188_REFERENCE_PEER", drivers / "cjt188/tests/fixtures/manual_peer.py"),
        ("dlt645", "reference_peer", "all_control_families_preserve_edition_reply_and_uncertainty_on_real_tcp", "NG_DLT645_REFERENCE_PEER", drivers / "dlt645/tests/fixtures/manual_peer.py"),
        ("s7", "lib", "connection::reference_tests::snap7_real_collection_and_actions_preserve_native_memory_and_rejection",
         "NG_S7_REFERENCE_PEER", refs / "snap7-peer"),
        ("mc", "lib", "connection::reference_tests::vendor_peer_actual_collection_writes_long_services_rejection_and_joined_shutdown",
         "NG_MC_REFERENCE_PEER", drivers / "mc/tests/fixtures/vendor_peer.py"),
        ("iec61850", "lib", "tests::reference_peer_association_discovery_types_poll_aliases_and_join",
         "NG_IEC61850_MMS_REFERENCE_PEER", refs / "mms-peer"),
    ]
    external = [("ng-driver-" + d, target)
                for d, target, *_ in cases if target != "lib"]
    packages = [word for pkg, _ in external for word in ("-p", pkg)]
    targets = [word for target in sorted({t for _, t in external}) for word in ("--test", target)]
    build = command(["cargo", "test", "--release", "--locked", "--offline", "-j", "2", *packages, *targets,
                     "--no-run", "--message-format=json-render-diagnostics"], work / "live-drivers.stdout", timeout=7200)
    binaries = {(case["package"], "lib"): Path(case["artifact"]) for case in components["cases"] if case["target"] == "lib"}
    for line in build.read_bytes().splitlines():
        if line.startswith(b"{"):
            event = json.loads(line)
            if event.get("reason") == "compiler-artifact" and event.get("executable") and "test" in event["target"]["kind"]:
                package = tomllib.loads(Path(event["manifest_path"]).read_text())["package"]["name"]
                binaries[package, event["target"]["name"]] = Path(event["executable"])
    result, remaining = {}, []
    for driver, target, name, variable, default in cases:
        try:
            pkg = "ng-driver-" + driver
            cwd = drivers / driver
            binary = binaries[pkg, target]
            peer = Path(os.environ.get(variable, default)).absolute()
            require(peer.is_file(), f"{variable} requires {peer}")
            context = mms_server(work, peer) if driver == "iec61850" else nullcontext(
                {variable: str(peer)})
            with context as inputs:
                log = command([binary, name, "--ignored", "--exact", "--test-threads=1"], work / f"live-{driver}.stdout",
                              cwd=cwd, env={**env, **inputs}, timeout=360)
            require(evaluate("case", path=str(log), name=name), f"No passing execution of {name}")
            result[driver] = {"case": name, "test_sha256": digest(binary), "output_sha256": digest(log)}
            result[driver]["peer_sha256"] = digest(peer)
        except (KeyError, OSError, ValueError, subprocess.SubprocessError) as error:
            remaining.append(f"{driver}: {error}")
    return {"cases": result, "remaining": remaining}


def thingsboard(work, component_report):
    binary = next(Path(case["artifact"]) for case in component_report["cases"] if case["package"] == "ng-gateway-core")
    output = command(["cargo", "build", "--locked", "--offline", "--release", "-j", "2",
                      "-p", "ng-plugin-thingsboard", "--message-format=json-render-diagnostics"], work / "native-plugin.stdout")
    image, = [Path(f) for line in output.read_text().splitlines() if line.startswith("{")
              for row in [json.loads(line)] if row.get("reason") == "compiler-artifact" and
              row["target"]["name"] == "ng_plugin_thingsboard" for f in row["filenames"] if Path(f).suffix in (".so", ".dylib")]
    with mosquitto(work / "mqtt") as port:
        for case, hook in [("actual_step3_generation_switch_ingress_forwarder_native_peer_readback", False),
                           ("actual_core_northward_app_records_only_the_native_puback_and_joins_shutdown", True)]:
            name = "northward::extension::tests::native_instance::" + case
            base = {"NG_TEST_THINGSBOARD_IMAGE": str(image), "NG_TEST_THINGSBOARD_MQTT_PORT": str(port)}
            def run(extra):
                log = command([binary, name, "--exact", "--ignored", "--test-threads=1"], work / (case + ".stdout"),
                              cwd=ROOT / "ng-gateway-core", env={**base, **extra}, timeout=180)
                require(evaluate("case", path=str(log), name=name), f"No execution of {name}")
            if hook:
                with held_puback(work / "mqtt", port) as extra:
                    run(extra)
            else:
                run({})
    return {"executed": 2, "core_sha256": digest(binary), "image_sha256": digest(image)}


def qualify(work, suite, components):
    env = tools_environment()
    host, artifacts = cohort(work)
    checks = {
        "native_host_installation": lambda: browser(host, env, "native-cohort-installation.spec.ts", 1),
        "acquisition_protocol_peers": lambda: acquisition(work, env, components),
        "opcua_read_window": lambda: browser(host, {**env, "NG_A4_OPCUA_PYTHON": executable(
            "NG_A4_OPCUA_PYTHON", TARGET / "reference-peers/python/bin/python")}, "opcua-read-window.spec.ts", 2),
        "external_driver_attribute_scopes": lambda: scopes(work, host, env),
    } if suite == "collection" else {
        "monitor_browser_server_cursor": lambda: monitored_browser(host, env),
        "kafka_pulsar_opcua_peer_readbacks": lambda: broker_browser(host, env),
        "thingsboard_mosquitto": lambda: thingsboard(work, components),
        "mapped_latest_recovery": lambda: qualify_mapped_coalescence(work / "mapped-latest-recovery", host,
                env["NG_GATEWAY_MODBUS_REFERENCE_PEER"], env["NG__GENERAL__ENGINEERING__VALIDATOR_PATH"]),
    }
    results, remaining = {}, []
    for name, run in checks.items():
        try:
            results[name] = run()
            remaining.extend(f"{name}: {detail}" for detail in results[name].get("remaining", []))
        except (OSError, ValueError, RuntimeError, AssertionError, subprocess.SubprocessError) as error:
            remaining.append(f"{name}: {error}")
    require(artifacts == {path.name: digest(path) for path in host.iterdir() if path.is_file()},
            "Installed product cohort changed during peer execution")
    return {"cohort": artifacts, "verified": results}, remaining
