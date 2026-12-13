#!/usr/bin/env python3.13
"""Qualify the staged SDK, the independent budget host and both installation roles."""

import argparse
from contextlib import closing, contextmanager
from hashlib import sha256
import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import sys
from pathlib import Path
import re
import socket
import sqlite3
import subprocess
import tarfile
from tempfile import TemporaryDirectory
import threading
import time
import tomllib
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen
from uuid import uuid4

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from check import ROOT, digest, require, unique_object
from fixture_inputs import CASE_ROOT, materialize
from rust_cases import verify_case
from release.identity import ABI_HEADER, PACKAGES, VERSION

PLAN_ADMISSION = "admission::one_plan_owns_one_exact_charge_until_the_last_reference"
FIXTURES = ROOT / CASE_ROOT / "AR005" / "sdk_installation"
IMAGE_DIGEST = re.compile(r"[^\s]+@sha256:[0-9a-f]{64}")


def validate(data):
    """Pass structured metadata to the same Rust verifier that owns the SDK release contract."""
    binary = os.environ.get("NG_GATEWAY_VERIFIER")
    cmd = [binary] if binary else ["cargo", "xtask"]
    result = subprocess.run([*cmd, "sdk", "validate"], cwd=ROOT, input=json.dumps(data).encode(),
                            capture_output=True, timeout=240, check=False)
    require(result.returncode == 0, result.stderr.decode(errors="replace")[-2048:])


def check_archived_sources(packages, sources, *, version=VERSION, header=ABI_HEADER):
    """Stream the Cargo tar members without extracting paths to the filesystem."""
    checksums, members = {}, {}
    for name in PACKAGES:
        prefix = f"{name}-{version}"
        archive = packages / (prefix + ".crate")
        checksums[name] = digest(archive)
        entries = members[name] = {}
        total = 0
        with tarfile.open(archive) as package:
            for entry in package:
                if entry.isdir():
                    continue
                path = entry.name.removeprefix(prefix + "/")
                total += entry.size
                require(entry.isfile() and path != entry.name and path not in entries
                        and Path(path).as_posix() == path and not Path(path).is_absolute() and ".." not in Path(path).parts
                        and 0 <= entry.size and total <= 64 * 1024 * 1024, f"Invalid package member in {prefix}")
                with package.extractfile(entry) as stream:
                    entries[path] = sha256(stream.read()).hexdigest()
        require(checksums[name] == digest(archive), f"Archive changed during inspection: {name}")
    validate({"kind": "archives", "version": version, "header": header, "members": members, "sources": sources})
    return checksums


def verify_workspace_graph(metadata):
    validate({"kind": "graph", "metadata": metadata})


@contextmanager
def registry(packages, *, advertised_host="127.0.0.1"):
    """Serve the actual four Cargo archives from an anonymous loopback index."""
    metadata = subprocess.check_output(["cargo", "metadata", "--locked", "--offline", "--all-features",
                                        "--format-version", "1"], cwd=ROOT, timeout=90)
    verify_workspace_graph(json.loads(metadata))
    staging = packages / "tmp-registry"
    entries, archives, sums = {}, {}, {}
    for name in PACKAGES:
        file = f"{name}-{VERSION}.crate"
        packed = packages / file
        checksum = digest(packed)
        require(digest(staging / file) == checksum, f"Cargo staged another {name} archive")
        archive = packed.read_bytes()
        index = staging / "index" / "ng" / "-g" / name
        versions = (json.loads(line) for line in index.read_bytes().splitlines())
        (row,) = [entry for entry in versions if entry["vers"] == VERSION]
        require(row["name"] == name and row["cksum"] == checksum, f"Invalid staging index for {name}")
        for dependency in row["deps"]:
            if (dependency.get("package") or dependency["name"]) in PACKAGES:
                dependency["registry"] = None
        entries[f"/ng/-g/{name}"] = (json.dumps(row) + "\n").encode()
        archives[f"/download/{name}/{VERSION}"] = archive
        sums[name] = checksum

    class Index(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_GET(self):
            if self.path == "/config.json":
                endpoint = f"http://{advertised_host}:{self.server.server_port}/download"
                data = json.dumps({"dl": endpoint + "/{crate}/{version}", "auth-required": False}).encode()
            else:
                data = entries.get(self.path) or archives.get(self.path)
            if data is None:
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    with ThreadingHTTPServer(("127.0.0.1", 0), Index) as server:
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            yield f"sparse+http://{advertised_host}:{server.server_port}/", sums
        finally:
            server.shutdown()
            thread.join()


def stage_consumer(role, work, index):
    """Prepare the original consumer with the selected release registry."""
    paths = materialize(FIXTURES / role, work)
    manifest = work / "Cargo.toml"
    contents = manifest.read_text()
    for name in ("ng-gateway-sdk", "ng-gateway-models"):
        direct = f'{name} = "={VERSION}"'
        if direct in contents:
            contents = contents.replace(
                direct, f'{name} = {{ version = "={VERSION}", registry = "foundation" }}'
            )
    manifest.write_text(contents)
    config = work / ".cargo"
    config.mkdir()
    (config / "config.toml").write_text(f'[registries.foundation]\nindex = "{index}"\n')
    return paths


def lock_consumer(role, work, index, sums, environment):
    """Verify the four SDK crates selected by the consumer's actual Cargo lock."""
    subprocess.run(["cargo", "generate-lockfile"], cwd=work, env=environment, check=True, timeout=240)
    lock = work / "Cargo.lock"
    recorded = tomllib.loads(lock.read_text())["package"]
    for name, checksum in sums.items():
        (package,) = [item for item in recorded if item["name"] == name]
        require(
            package["version"] == VERSION
            and package["checksum"] == checksum
            and package["source"] in {index, f"registry+{index}"},
            f"{role} used a different {name}",
        )
    return lock


def build_consumer(role, work, index, sums, compiler, *, target=None, intermediates=None):
    """Build the selected current source from an empty Cargo home and verify its lock."""
    paths = stage_consumer(role, work, index)
    cargo_home = work / "cargo-home"
    cargo_home.mkdir()
    environment = {
        key: value
        for key, value in os.environ.items()
        if not key.startswith(("NG_", "CARGO_", "RUSTUP_", "RUSTFLAGS"))
    }
    environment.update(RUSTUP_TOOLCHAIN=compiler, CARGO_HOME=str(cargo_home), CARGO_BUILD_JOBS="2")
    if target is not None:
        environment["CARGO_TARGET_DIR"] = str(target)
    if intermediates is not None:
        environment["CARGO_BUILD_BUILD_DIR"] = str(intermediates)
    lock = lock_consumer(role, work, index, sums, environment)
    subprocess.run(
        ["cargo", "build", "--release", "--locked", "--quiet"],
        cwd=work,
        env=environment,
        check=True,
        timeout=600,
    )
    require(
        all(digest(FIXTURES / role / name) == checksum for name, checksum in paths.items()),
        f"Canonical {role} consumer inputs changed during staging",
    )
    release = (target if target is not None else work / "target") / "release"
    (artifact,) = [
        file
        for file in release.iterdir()
        if file.stem == f"libfoundation_sdk_{role}_consumer" and file.suffix in {".dylib", ".so"}
    ]
    built = {"inputs_sha256": paths, "lock_sha256": digest(lock), "image_sha256": digest(artifact)}
    if role == "southward":
        outcome = work / "plan-admission.log"
        with outcome.open("xb") as output:
            subprocess.run(["cargo", "test", "--locked", "--offline", "--release", "--lib", PLAN_ADMISSION,
                            "--", "--exact", "--test-threads=1"], cwd=work, env=environment,
                           stdout=output, check=True, timeout=600)
        require(verify_case(outcome, PLAN_ADMISSION) and digest(artifact) == built["image_sha256"],
                "The staged Modbus consumer did not prove exact plan admission")
        built["admission_sha256"] = digest(outcome)
    return artifact, built


def budget_sources(directory):
    """Use the shipped ABI and the independent test program in an isolated compiler directory."""
    directory.mkdir()
    for name, source in (("sdk.h", ROOT / "ng-gateway-sdk" / ABI_HEADER),
                         ("budget_host.c", ROOT / "ng-gateway-xtask/tests/fixtures/peers/budget_host.c")):
        (directory / name).write_bytes(source.read_bytes())


def budget_proof(directory, binary, data):
    trace = json.loads(data, object_pairs_hook=unique_object)
    validate({"kind": "budget", "trace": trace})
    return {"trace": trace, "host_sha256": digest(binary),
            "source_sha256": digest(directory / "budget_host.c"), "header_sha256": digest(directory / "sdk.h")}


def local_budget(work, plugin):
    directory, binary = work / "owner", work / "check-budget"
    budget_sources(directory)
    subprocess.run(["cc", "-std=c11", "-Wall", "-Wextra", "-Werror", "-O2",
                    directory / "budget_host.c", plugin, f"-Wl,-rpath,{plugin.parent}", "-o", binary],
                   check=True, timeout=90)
    return budget_proof(directory, binary, subprocess.check_output([binary], cwd=work, timeout=30))


def exercise(work, host, driver, plugin, peer, validator, broker):
    """Run both registry-built images through the same owned Gateway and SQLite file."""
    endpoint = subprocess.check_output(
        ["docker", "context", "inspect", "--format", "{{.Endpoints.docker.Host}}"], text=True, timeout=10
    ).strip()
    require(endpoint.startswith("unix://"), "SDK staging needs the local Docker engine")
    docker = ["docker", "--host", endpoint]
    work.mkdir(mode=0o700)
    broker_config = work / "mosquitto.conf"
    broker_config.write_text("listener 1883 0.0.0.0\nallow_anonymous true\npersistence false\nlog_type all\n")
    host_sha = digest(host)
    plugin_sha = digest(plugin)
    driver_sha = digest(driver)
    topic = "foundation/reference/native-batch"

    def until(check, description, timeout=25):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if result := check():
                return result
            time.sleep(0.12)
        raise TimeoutError(description)

    with socket.socket() as port:
        port.bind(("127.0.0.1", 0))
        selected = port.getsockname()[1]
    origin = f"http://127.0.0.1:{selected}"
    settings = work / "gateway.toml"
    settings.write_text(f"""[general]
runtime_dir = {json.dumps(str(work))}
[general.engineering]
validator_path = {json.dumps(str(validator))}
[web]
host = "127.0.0.1"
port = {selected}
[web.ui]
enabled = false
""")
    run_env = {key: value for key, value in os.environ.items() if not key.startswith("NG_")}
    token = None

    def http(method, path, data=None, *, file=None):
        headers = {"X-Gateway-Contract": "boot", "Origin": origin}
        if token is not None:
            headers["Authorization"] = f"Bearer {token}"
        if file:
            boundary = uuid4().hex
            headers["Content-Type"] = f"multipart/form-data; boundary={boundary}"
            data = (
                (
                    f'--{boundary}\r\nContent-Disposition: form-data; name="file"; filename="{file.name}"\r\n'
                    "Content-Type: application/octet-stream\r\n\r\n"
                ).encode()
                + file.read_bytes()
                + f"\r\n--{boundary}--\r\n".encode()
            )
        elif data is not None:
            headers["Content-Type"] = "application/json"
            data = json.dumps(data).encode()
        try:
            with urlopen(
                Request(origin + path, data=data, headers=headers, method=method), timeout=12
            ) as result:
                return result.status, result.read()
        except HTTPError as failure:
            with closing(failure):
                return failure.status, failure.read()

    def api(method, path, data=None, *, file=None):
        status, binary = http(method, "/api" + path, data, file=file)
        assert status == 200, (method, path, status, None if path.startswith("/auth") else binary[:450])
        return json.loads(binary)["data"]

    def login(password):
        return api(
            "POST",
            "/auth/login",
            {"username": "system_admin", "password": password, "request_id": str(uuid4())},
        )["token"]

    def stop(child):
        if child is not None and child.poll() is None:
            child.terminate()
            try:
                child.wait(timeout=15)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait(timeout=4)
                raise

    instance = None
    peer_child = None
    container = subprocess.check_output(
        docker
        + [
            "run",
            "--rm",
            "--detach",
            "--pull",
            "never",
            "--publish",
            "127.0.0.1::1883",
            "--mount",
            f"type=bind,src={broker_config},dst=/mosquitto/config/mosquitto.conf,readonly",
            broker,
        ],
        text=True,
        timeout=30,
    ).strip()
    if not re.fullmatch(r"[0-9a-f]{64}", container):
        raise RuntimeError("Docker did not return the owned broker identity")
    try:
        address = subprocess.check_output(
            docker + ["port", container, "1883/tcp"], text=True, timeout=10
        ).strip()
        if not address.startswith("127.0.0.1:"):
            raise RuntimeError("Expected isolated MQTT broker loopback")
        with (work / "gateway.log").open("wb") as log, (work / "peer.jsonl").open("wb") as native_log:
            try:
                peer_child = subprocess.Popen([peer], cwd=work, stdout=native_log, stderr=native_log)

                def peer_ready():
                    lines = (work / "peer.jsonl").read_bytes().splitlines()
                    if lines:
                        row = json.loads(lines[0])
                        assert row["mode"] == "tcp" and row["library"] == "3.2.0"
                        return row["port"]
                    return None

                peer_port = until(peer_ready, "libmodbus readiness", 5)

                def start_gateway():
                    nonlocal instance
                    instance = subprocess.Popen(
                        [host, "--config", settings], cwd=work, env=run_env, stdout=log, stderr=log
                    )

                    def readiness():
                        if instance.poll() is not None:
                            raise RuntimeError(f"Owned Gateway exited {instance.returncode}")
                        try:
                            return http("GET", "/health/ready")[0] == 200
                        except URLError:
                            return False

                    until(readiness, "disposable Gateway readiness")

                subprocess.run(
                    [host, "--init-empty", "--config", settings], cwd=work, env=run_env,
                    stdout=log, stderr=log, check=True, timeout=60,
                )
                start_gateway()
                bootstrap = json.loads(
                    (work / "data/ng-gateway.db.identity/bootstrap-admin.json").read_bytes()
                )["password"]
                password = f"Disposable SDK operator {uuid4()}"
                token = login(bootstrap)
                api("PUT", "/auth/password", {"old_password": bootstrap, "new_password": password})
                token = login(password)
                probed = api("POST", "/plugin/probe", file=plugin)
                assert probed is not None, probed
                assert api("POST", "/plugin/install", file=plugin) is True
                assert api("POST", "/driver/probe", file=driver) is not None
                assert api("POST", "/driver/install", file=driver) is True
                (plugin_record,) = [
                    row for row in api("GET", "/plugin/list") if row["pluginType"] == "foundation-reference-mqtt"
                ]
                (modbus,) = [
                    row
                    for row in api("GET", "/driver/list")
                    if row["driverType"] == "foundation-reference-modbus"
                ]
                api(
                    "POST",
                    "/channel",
                    {
                        "name": "sdk-registry-sample",
                        "driver_id": modbus["id"],
                        "status": 1,
                        "collection_type": 1,
                        "report_type": 1,
                        "period": 500,
                        "connection_policy": {
                            "connect_timeout_ms": "1000",
                            "read_timeout_ms": "1000",
                            "write_timeout_ms": "1000",
                        },
                        "driver_config": {"endpoint": f"127.0.0.1:{peer_port}"},
                    },
                )
                (channel,) = api("GET", "/channel/list")
                channel_id = channel["id"]
                api(
                    "POST",
                    "/device",
                    {
                        "channel_id": channel_id,
                        "device_name": "sdk-independent-register",
                        "device_type": "reference",
                        "driver_config": {"unit": 1},
                    },
                )
                (device,) = api("GET", f"/channel/{channel_id}/sub-devices")
                point_input = {
                    "device_id": device["id"], "name": "Staged SDK value",
                    "key": "sdk-reference-register", "type": 1, "data_type": 4, "access_mode": 2,
                    "unit": "kPa", "min_value": -13.25, "max_value": 1024.5,
                    "transform_data_type": None, "transform_scale": None, "transform_offset": None,
                    "transform_negate": False, "driver_config": {"address": 11},
                }
                invalid, _ = http("POST", "/api/point", {**point_input, "minValue": 13})
                assert invalid == 400 and api("GET", "/point/list") == []
                assert api("POST", "/point", point_input) is True

                def point_views():
                    (point,) = api("GET", "/point/list")
                    expected = {**point_input, "id": point["id"]}
                    assert point == expected and api("GET", f"/point/detail/{point['id']}") == expected
                    page = api("GET", f"/point/page?device_id={device['id']}&key=sdk-reference-register")
                    assert page["total"] == "1" and page["records"] == [expected]
                    return expected

                original_point = point_views()
                settings_app = {"endpoint": address, "topic": topic}
                api(
                    "POST",
                    "/northward-app",
                    {
                        "pluginId": plugin_record["id"],
                        "name": "staged-sdk-mqtt",
                        "description": "Independent SDK MQTT",
                        "config": settings_app,
                        "retryPolicy": {},
                        "queuePolicy": {
                            "latestCapacity": 20,
                            "latestMaxBytes": 1048576,
                            "deliveryMaxInFlight": 2,
                            "replyMaxInFlight": 1,
                            "deliveryMaxPayloadBytes": 16384,
                            "deliveryTimeoutMs": 3000,
                            "deliveryRetryMs": 500,
                        },
                    },
                )
                (app,) = api("GET", "/northward-app/list")
                api(
                    "POST",
                    "/northward-sub",
                    {"app_id": app["id"], "all_devices": True, "device_ids": None, "priority": 0},
                )
                subscriber = docker + [
                    "exec",
                    container,
                    "mosquitto_sub",
                    "-h",
                    "127.0.0.1",
                    "-t",
                    topic,
                    "-q",
                    "1",
                    "-C",
                    "12",
                    "-W",
                    "18",
                ]

                def receive(expected):
                    completed = subprocess.run(subscriber, capture_output=True, text=True, timeout=22)
                    messages = [json.loads(line) for line in completed.stdout.splitlines() if line]
                    samples = [
                        value
                        for message in messages
                        for value in message.get("Telemetry", {}).get("values", [])
                        if value.get("pointKey") == "sdk-reference-register"
                    ]
                    if not samples:
                        kinds = sorted({kind for message in messages for kind in message})
                        raise RuntimeError(
                            f"Independent broker subscriber saw {len(messages)} {kinds} messages, status {completed.returncode}"
                        )
                    matches = [sample for sample in samples if sample.get("value") == expected]
                    assert matches, [(sample.get("pointKey"), sample.get("value")) for sample in samples[:6]]
                    return len(matches)

                api("PUT", "/channel/change-status", {"id": channel_id, "status": 0})
                first = receive(11)
                (point,) = api("GET", "/point/list")
                active = api("GET", f"/channel/detail/{channel_id}")["configuration"]
                assert active["desired_revision"] == active["applied_revision"] and active["state"] == "active"
                authority_id = str(uuid4())
                coords = {"host": "127.0.0.1", "port": peer_port, "unitId": 1}
                authority = api(
                    "POST",
                    "/control/authorities",
                    {"authorityId": authority_id, "label": "Independent Modbus register"},
                )
                api(
                    "POST",
                    f"/control/authorities/{authority_id}/verify",
                    {
                        "expectedRevision": authority["revision"],
                        "reason": "The peer owns this disposable register",
                        "evidence": coords,
                    },
                )
                route = api(
                    "PUT",
                    f"/control/routes/{device['id']}",
                    {
                        "authorityId": authority_id,
                        "channelId": channel_id,
                        "expectedRevision": None,
                        "reason": "Attach the typed native route",
                        "routeSnapshot": coords,
                    },
                )
                api(
                    "POST",
                    f"/control/routes/{device['id']}/verify",
                    {
                        "expectedRevision": route["revision"],
                        "reason": "Verify the local unit and holding register",
                        "evidence": {"unitId": 1, "register": 11},
                    },
                )
                write = {
                    "expectedChannelId": channel_id,
                    "expectedDeviceId": device["id"],
                    "expectedConfigurationRevision": active["applied_revision"],
                    "pointId": point["id"],
                    "value": 542,
                    "timeoutMs": 8000,
                    "idempotencyKey": str(uuid4()),
                }
                accepted = api("POST", "/point/write", write)
                operation = accepted["operation_id"]
                until(
                    lambda: api("GET", f"/control/operations/{operation}")["operation"]["state"]
                    == "serviceAccepted",
                    "governed external Modbus write echo",
                )
                changed = receive(542)
                database = work / "data/ng-gateway.db"
                original = database.stat()
                stop(instance)
                assert instance.returncode == 0
                with closing(sqlite3.connect(f"{database.as_uri()}?mode=ro", uri=True)) as observed_db:
                    row = observed_db.execute(
                        "SELECT unit,min_value,max_value,driver_config FROM point WHERE id=?",
                        (original_point["id"],),
                    ).fetchone()
                    assert row is not None and row[:3] == ("kPa", -13.25, 1024.5)
                    assert json.loads(row[3]) == {"address": 11}
                start_gateway()
                token = login(password)
                reopened = database.stat()
                assert (reopened.st_dev, reopened.st_ino) == (original.st_dev, original.st_ino)
                assert point_views() == original_point
                (installed,) = [
                    row for row in api("GET", "/plugin/list") if row["pluginType"] == "foundation-reference-mqtt"
                ]
                assert installed["id"] == plugin_record["id"]
                recovered = receive(542)
                assert api("POST", "/point/write", write)["operation_id"] == operation
                records = (work / "peer.jsonl").read_bytes().splitlines()
                observed = [json.loads(line) for line in records if b'"function":6,' in line]
                assert len(observed) == 1 and (observed[0]["address"], observed[0]["quantityOrValue"]) == (
                    11,
                    542,
                ), observed
                # Exercise the namespace declaration across both independently compiled images.
                api("PUT", "/channel/change-status", {"id": channel_id, "status": 1})
                scopes = ("client", "shared", "server")
                for index, scope in enumerate(scopes, start=12):
                    api("POST", "/point", {**point_input, "name": f"SDK {scope}", "key": f"scope-{scope}",
                        "type": 0, "driver_config": {"address": index, "scope": f"{scope}_attribute"}})
                api("PUT", "/channel/change-status", {"id": channel_id, "status": 0})
                received_scopes = {}
                deadline = time.monotonic() + 45
                while len(received_scopes) < len(scopes) and time.monotonic() < deadline:
                    result = subprocess.run(subscriber, capture_output=True, text=True, timeout=22)
                    for line in result.stdout.splitlines():
                        attributes = json.loads(line).get("Attributes", {})
                        for scope in scopes:
                            for value in attributes.get(f"{scope}_attributes", []):
                                key = value["pointKey"]
                                if key.startswith("scope-"):
                                    assert key == f"scope-{scope}" and value["value"] == 12 + scopes.index(scope)
                                    received_scopes[scope] = value["value"]
                assert set(received_scopes) == set(scopes), f"Missing external attribute readbacks: {received_scopes}"
                broker_log = subprocess.check_output(
                    docker + ["logs", container], stderr=subprocess.STDOUT, text=True, timeout=10
                )
                assert "Sending PUBACK to foundation-" in broker_log
                require(
                    (digest(host), digest(driver), digest(plugin)) == (host_sha, driver_sha, plugin_sha),
                    "The local host or consumer changed during execution",
                )
                stop(instance)
                assert instance.returncode == 0
                return {
                    "host_sha256": host_sha,
                    "southward_sha256": driver_sha,
                    "northward_sha256": plugin_sha,
                    "broker_image": broker,
                    "peer_sha256": digest(peer),
                    "physical_writes": len(observed),
                    "readback_samples": {
                        "initial": first,
                        "after_write": changed,
                        "after_restart": recovered,
                        "attribute_scopes": received_scopes,
                    },
                    "same_sqlite_file": True,
                    "same_operation_on_replay": True,
                    "broker_acknowledged": True,
                }
            except (OSError, ValueError, RuntimeError, AssertionError, subprocess.SubprocessError):
                for line in (work / "gateway.log").read_text(errors="replace").splitlines()[-14:]:
                    print(line[:370], flush=True)
                raise
            finally:
                try:
                    stop(instance)
                finally:
                    stop(peer_child)
    finally:
        subprocess.run(docker + ["stop", "--timeout", "5", container], check=True, timeout=12)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--packages", type=Path, default=ROOT / "target" / "package")
    parser.add_argument("--host", type=Path, required=True)
    parser.add_argument("--modbus-peer", type=Path, required=True)
    parser.add_argument("--validator", type=Path, required=True)
    parser.add_argument(
        "--broker-image", required=True, help="Locally available Mosquitto image by immutable digest"
    )
    args = parser.parse_args()
    try:
        require(IMAGE_DIGEST.fullmatch(args.broker_image), "The independent broker must use an OCI digest")
        compiler = subprocess.check_output(
            ["rustup", "show", "active-toolchain"], cwd=ROOT, text=True, timeout=10
        ).split()[0]
        with (
            TemporaryDirectory(prefix="ng-sdk-stage-") as directory,
            registry(args.packages.resolve()) as (index, sums),
        ):
            work = Path(directory).resolve()
            products, inputs = {}, {}
            for role in ("southward", "northward", "budget"):
                products[role], inputs[role] = build_consumer(role, work / role, index, sums, compiler)
            inputs["budget"]["budget"] = local_budget(work, products["budget"])
            result = exercise(
                work / "gateway",
                args.host.resolve(strict=True),
                products["southward"],
                products["northward"],
                args.modbus_peer.resolve(strict=True),
                args.validator.resolve(strict=True),
                args.broker_image,
            )
        print(json.dumps({"scope": "local_staging", "crates": sums, "consumers": inputs, "business": result}))
    except (
        AssertionError,
        OSError,
        RuntimeError,
        TypeError,
        KeyError,
        ValueError,
        subprocess.SubprocessError,
    ) as error:
        parser.exit(1, f"SDK staging qualification failed: {error}\n")


if __name__ == "__main__":
    main()
