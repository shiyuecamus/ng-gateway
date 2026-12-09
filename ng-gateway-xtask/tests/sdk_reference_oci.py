#!/usr/bin/env python3.13
"""Replay the actual SDK consumer journey on both members of a staged reference OCI index."""

import argparse
import hashlib
import io
import json
import re
import socket
import subprocess
import sys
import tarfile
import time
import traceback
from pathlib import Path
from shutil import copytree
from tempfile import TemporaryDirectory
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen
from uuid import uuid4

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "verification"))
from check import ROOT, digest, require
from release.public_release import DIGEST

FIXTURES = ROOT / "ng-gateway-xtask/tests/fixtures/policy/AR005/sdk_installation"
BROKER_IMAGE = re.compile(r"[^\s]+@sha256:[0-9a-f]{64}")


def until(probe, label, seconds=35):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if result := probe():
            return result
        time.sleep(0.2)
    raise TimeoutError(label)


def blob_path(value):
    require(DIGEST.fullmatch(value), f"Invalid OCI digest {value}")
    return "blobs/" + value.replace(":", "/", 1)


def descriptor(archive, value):
    """Validate a small descriptor before parsing its JSON."""
    with archive.extractfile(blob_path(value)) as member:
        content = member.read(8 * 1024 * 1024 + 1)
    require(
        len(content) <= 8 * 1024 * 1024 and "sha256:" + hashlib.sha256(content).hexdigest() == value,
        f"OCI descriptor bytes differ from {value}",
    )
    return json.loads(content)


class CheckedBlob:
    """Bind original layer bytes while passing them to the local Docker engine."""

    def __init__(self, source):
        self.source = source
        self.sha = hashlib.sha256()

    def read(self, size):
        data = self.source.read(size)
        self.sha.update(data)
        return data


def load_image(archive, manifest, docker):
    """Pass the original configuration and ordered layers in Docker's load format."""
    config = manifest["config"]["digest"]
    configuration = config[7:] + ".json"
    layers = [(row["digest"][7:] + ".tar.gz", row["digest"]) for row in manifest["layers"]]
    wrapper = [{"Config": configuration, "RepoTags": [], "Layers": [name for name, _ in layers]}]
    with subprocess.Popen(docker + ["image", "load"], stdin=subprocess.PIPE, stdout=sys.stderr) as loader:
        with tarfile.open(fileobj=loader.stdin, mode="w|") as material:
            item = tarfile.TarInfo("manifest.json")
            contents = json.dumps(wrapper).encode()
            item.size = len(contents)
            material.addfile(item, io.BytesIO(contents))
            for name, value in dict([(configuration, config), *layers]).items():
                path = blob_path(value)
                entry = tarfile.TarInfo(name)
                entry.size = archive.getmember(path).size
                with archive.extractfile(path) as original:
                    checker = CheckedBlob(original)
                    material.addfile(entry, checker)
                require("sha256:" + checker.sha.hexdigest() == value, f"OCI blob changed: {value}")
        loader.stdin.close()
        require(loader.wait(timeout=120) == 0, "The local Docker engine refused the OCI image")
    return config


def pin_images(archive_path, index, docker):
    """Load and cross-check the two exact Linux image configurations."""
    with tarfile.open(archive_path) as archive:
        actual = descriptor(archive, index)
        linux = [
            (row["platform"]["architecture"], row["digest"])
            for row in actual["manifests"]
            if row.get("platform", {}).get("os") == "linux"
        ]
        require(
            len(linux) == 2 and {arch for arch, _ in linux} == {"arm64", "amd64"},
            "The staged index needs exactly the approved Linux platforms",
        )
        images = {}
        for arch, child in linux:
            manifest = descriptor(archive, child)
            configuration = descriptor(archive, manifest["config"]["digest"])
            require(
                configuration["os"] == "linux" and configuration["architecture"] == arch,
                f"OCI configuration differs from linux/{arch}",
            )
            loaded = load_image(archive, manifest, docker)
            identity = subprocess.check_output(
                docker + ["image", "inspect", "--format", "{{.Os}}/{{.Architecture}} {{.Id}}", loaded],
                text=True,
                timeout=12,
            ).strip()
            require(identity == f"linux/{arch} {loaded}", f"Loaded image identity differs for linux/{arch}")
            images[arch] = loaded
    return images


def retain_container_output(docker, container, directory, label):
    """Preserve the owned process output and exit state before removing its container."""
    try:
        with (directory / f"{label}.log").open("wb") as output:
            logs = subprocess.run(docker + ["logs", container], stdout=output, stderr=subprocess.STDOUT,
                                  timeout=15, check=False)
        with (directory / f"{label}-state.json").open("wb") as output:
            state = subprocess.run(docker + ["inspect", "--format", "{{json .State}}", container],
                                   stdout=output, stderr=subprocess.DEVNULL, timeout=12, check=False)
        receipt = {"logs_exit_code": logs.returncode, "inspect_exit_code": state.returncode}
    except (OSError, subprocess.SubprocessError) as error:
        receipt = {"capture_error": str(error)}
    (directory / f"{label}-capture.json").write_text(json.dumps(receipt) + "\n")


def replay(docker, work, broker, mqtt_port, peer, modules, arch, image, version, commit):
    """Observe the actual field write, original SQLite restart and pre-installation restore."""
    catalog = json.loads((modules / f"linux_{arch}/staging.json").read_bytes())
    binaries = {}
    for role in ("southward", "northward"):
        lib = modules / f"linux_{arch}/libphase01_sdk_{role}_consumer.so"
        expected = catalog["consumers"][role]
        require(digest(lib) == expected["module_sha256"], f"Linux {arch} {role} module changed")
        fixture = FIXTURES / role
        source_names = ("Cargo.toml", "src/lib.rs")
        if commit:
            source = {
                name: hashlib.sha256(subprocess.check_output(
                    ["git", "--no-replace-objects", "cat-file", "blob", f"{commit}:{(fixture / name).relative_to(ROOT)}"],
                    cwd=ROOT, timeout=15)).hexdigest() for name in source_names
            }
        else:
            source = {name: digest(fixture / name) for name in source_names}
        require(expected["inputs_sha256"] == source, f"Linux {arch} {role} source differs from its release")
        binaries[role] = lib
    topic = f"phase01/sdk/{arch}/{uuid4().hex}"
    data = work / f"{arch}-data"
    data.mkdir(mode=0o700)
    # Native Linux Docker and the two independent peers can share host loopback.
    host_address = None
    network = ["--publish", "127.0.0.1::5678"]
    if sys.platform == "linux":
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            port = listener.getsockname()[1]
        host_address = f"127.0.0.1:{port}"
        network = ["--network", "host", "--env", "NG__WEB__HOST=127.0.0.1", "--env", f"NG__WEB__PORT={port}"]
    assert (
        subprocess.check_output(
            docker + ["image", "inspect", "--format", "{{.Architecture}}", image], text=True, timeout=10
        ).strip()
        == arch
    )
    current_contract = version in ("0.3.0", "0.4.0")
    require(current_contract or version == "0.2.0", "No qualified reference journey exists for this SDK version")
    if current_contract:
        subprocess.run(docker + [
            "run", "--rm", "--network", "none", "--pull", "never", "--platform", f"linux/{arch}",
            "--mount", f"type=bind,src={data},dst=/app/data", image,
            "./bin/ng-gateway-bin", "--init-empty", "--config", "/app/gateway.toml",
        ], check=True, stdout=subprocess.DEVNULL, timeout=90)
    container = subprocess.check_output(
        docker
        + [
            "run",
            "--detach",
            "--pull",
            "never",
            "--platform",
            f"linux/{arch}",
            *network,
            "--mount",
            f"type=bind,src={data},dst=/app/data",
            image,
        ],
        text=True,
        timeout=25,
    ).strip()
    assert re.fullmatch(r"[0-9a-f]{64}", container)
    origin = None
    token = None

    def command(*args):
        return subprocess.check_output(docker + ["exec", container, *args], text=True, timeout=13).strip()

    def connectivity(method, path, payload=None, file=None):
        headers = {"X-Gateway-Contract": "boot", "Origin": origin}
        if token:
            headers["Authorization"] = "Bearer " + token
        body = None
        if file is not None:
            boundary = uuid4().hex
            headers["Content-Type"] = "multipart/form-data; boundary=" + boundary
            body = (
                (
                    f'--{boundary}\r\nContent-Disposition: form-data; name="file"; filename="{file.name}"\r\n'
                    "Content-Type: application/octet-stream\r\n\r\n"
                ).encode()
                + file.read_bytes()
                + f"\r\n--{boundary}--\r\n".encode()
            )
        elif payload is not None:
            headers["Content-Type"] = "application/json"
            body = json.dumps(payload).encode()
        with urlopen(Request(origin + path, data=body, headers=headers, method=method), timeout=16) as result:
            return result.status, result.read()

    def management_fields(fields):
        if current_contract:
            return fields
        historical = {}
        for key, value in fields.items():
            old_key = re.sub(r"_([a-z])", lambda match: match[1].upper(), key)
            if key == "connection_policy":
                value = management_fields(value)
            elif key in {"connect_timeout_ms", "read_timeout_ms", "write_timeout_ms"}:
                value = int(value)
            historical[old_key] = value
        return historical

    def api(method, path, payload=None, file=None):
        if payload is not None and (method, path) in {
            ("POST", "/channel"), ("POST", "/device"), ("POST", "/point"),
            ("POST", "/northward-sub"), ("POST", "/auth/login"), ("PUT", "/auth/password"),
        }:
            payload = management_fields(payload)
        try:
            status, body = connectivity(method, "/api" + path, payload, file)
        except HTTPError as failure:
            with failure:
                detail = "" if path.startswith("/auth") else failure.read(550).decode(errors="replace")
            raise RuntimeError(f"{method} {path} returned {failure.code} {detail}") from failure
        assert status == 200
        return json.loads(body)["data"]

    def require_duplicate_driver(file):
        try:
            connectivity("POST", "/api/driver/install", file=file)
        except HTTPError as failure:
            with failure:
                assert (
                    failure.code == (409 if current_contract else 400)
                    and (current_contract or b"duplicate entity for driver type and version" in failure.read(2048))
                )
            return
        raise ValueError("The already installed driver version was accepted twice")

    def health():
        current = host_address
        if current is None:
            current = subprocess.check_output(
                docker + ["port", container, "5678/tcp"], text=True, timeout=10
            ).strip()
        assert current.startswith("127.0.0.1:")
        target = "http://" + current

        def healthy():
            try:
                with urlopen(target + ("/health/ready" if current_contract else "/health"), timeout=2) as check:
                    return check.status == 200
            except (OSError, URLError):
                return False

        until(healthy, f"{arch} health")
        return target

    def login(secret):
        return api(
            "POST", "/auth/login", {"username": "system_admin", "password": secret, "request_id": str(uuid4())}
        )["token"]

    def sample(expected):
        query = docker + [
            "exec",
            broker,
            "mosquitto_sub",
            "-h",
            "127.0.0.1",
            "-t",
            topic,
            "-q",
            "1",
            "-C",
            "10",
            "-W",
            "22",
        ]
        receive = subprocess.run(query, capture_output=True, text=True, check=False, timeout=27)
        messages = [json.loads(line) for line in receive.stdout.splitlines() if line]
        inbound = [
            value
            for message in messages
            for value in message.get("Telemetry", {}).get("values", [])
            if value.get("pointKey") == "sdk-linux-register"
        ]
        assert receive.returncode == 0 and any(row.get("value") == expected for row in inbound), (
            arch,
            expected,
            len(inbound),
            receive.returncode,
        )
        return sum(row.get("value") == expected for row in inbound)

    oracle_log = work / f"{arch}-modbus.jsonl"
    try:
        origin = health()
        source = command("sha256sum", "bin/ng-gateway-bin").split()[0]
        proxy = "127.0.0.1" if host_address is not None else command(
            "getent", "ahostsv4", "host.docker.internal"
        ).split()[0]
        assert re.fullmatch(r"[0-9.]+", proxy)
        with oracle_log.open("wb") as out, subprocess.Popen([peer], stdout=out, stderr=out) as native:
            try:

                def ready():
                    rows = oracle_log.read_bytes().splitlines()
                    if not rows:
                        return None
                    first = json.loads(rows[0])
                    assert first["mode"] == "tcp" and first["library"] == "3.2.0"
                    return first["port"]

                modbus_port = until(ready, "independent libmodbus listener", 5)
                bootstrap = json.loads(command("cat", "data/ng-gateway.db.identity/bootstrap-admin.json"))[
                    "password"
                ]
                password = f"Isolated Linux SDK operator {uuid4()}"
                token = login(bootstrap)
                api("PUT", "/auth/password", {"old_password": bootstrap, "new_password": password})
                token = login(password)
                installation = command("sha256sum", "data/ng-gateway.db.identity/installation.json").split()[
                    0
                ]
                prior = work / f"{arch}-pre-installation"
                subprocess.run(
                    docker + ["stop", "--timeout", "12", container],
                    check=True,
                    stdout=subprocess.DEVNULL,
                    timeout=17,
                )
                copytree(data, prior)
                assert (prior / "ng-gateway.db").is_file()
                assert digest(prior / "ng-gateway.db.identity/installation.json") == installation
                subprocess.run(
                    docker + ["start", container], check=True, stdout=subprocess.DEVNULL, timeout=20
                )
                origin = health()
                token = login(password)
                assert api("POST", "/driver/probe", file=binaries["southward"]) is not None
                assert api("POST", "/driver/install", file=binaries["southward"]) is True
                assert api("POST", "/plugin/probe", file=binaries["northward"]) is not None
                assert api("POST", "/plugin/install", file=binaries["northward"]) is True
                require_duplicate_driver(binaries["southward"])
                (external_driver,) = [
                    row
                    for row in api("GET", "/driver/list")
                    if row["driverType"] == "phase01-reference-modbus"
                ]
                (external_plugin,) = [
                    row for row in api("GET", "/plugin/list") if row["pluginType"] == "phase01-reference-mqtt"
                ]
                assert external_driver["checksum"] == digest(binaries["southward"])
                assert external_plugin["checksum"] == digest(binaries["northward"])
                references = f"/driver/referenced/{external_driver['id']}"
                assert api("GET", references) is False
                api(
                    "POST",
                    "/channel",
                    {
                        "name": "linux-sdk-reference",
                        "driver_id": external_driver["id"],
                        "status": 1,
                        "collection_type": 1,
                        "report_type": 1,
                        "period": 500,
                        "connection_policy": {
                            "connect_timeout_ms": "1000",
                            "read_timeout_ms": "1000",
                            "write_timeout_ms": "1000",
                        },
                        "driver_config": {"endpoint": f"{proxy}:{modbus_port}"},
                    },
                )
                (channel,) = api("GET", "/channel/list")
                channel_id = channel["id"]
                assert api("GET", references) is True
                api(
                    "POST",
                    "/device",
                    {
                        "channel_id": channel_id,
                        "device_name": "sdk-linux-peer",
                        "device_type": "reference",
                        "driver_config": {"unit": 1},
                    },
                )
                (device,) = api("GET", f"/channel/{channel_id}/sub-devices")
                api(
                    "POST",
                    "/point",
                    {
                        "device_id": device["id"],
                        "name": "Staged SDK register",
                        "key": "sdk-linux-register",
                        "type": 1,
                        "data_type": 4,
                        "access_mode": 2,
                        "unit": None,
                        "min_value": None,
                        "max_value": None,
                        "transform_data_type": None,
                        "transform_scale": None,
                        "transform_offset": None,
                        "transform_negate": False,
                        "driver_config": {"address": 11},
                    },
                )
                api(
                    "POST",
                    "/northward-app",
                    {
                        "pluginId": external_plugin["id"],
                        "name": "staged-sdk",
                        "description": "Independent MQTT",
                        "config": {"endpoint": f"{proxy}:{mqtt_port}", "topic": topic},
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
                api("PUT", "/channel/change-status", {"id": channel_id, "status": 0})
                first = sample(11)
                revision = api("GET", f"/channel/detail/{channel_id}")["configuration"]
                assert (
                    revision["state"] == "active"
                    and revision["applied_revision" if current_contract else "appliedRevision"] == revision["desired_revision" if current_contract else "desiredRevision"]
                )
                (point,) = api("GET", "/point/list")
                authority = str(uuid4())
                physical = {"host": proxy, "port": modbus_port, "unitId": 1}
                created = api(
                    "POST",
                    "/control/authorities",
                    {"authorityId": authority, "label": "Independent test register"},
                )
                api(
                    "POST",
                    f"/control/authorities/{authority}/verify",
                    {
                        "expectedRevision": created["revision"],
                        "reason": "Independent Modbus memory",
                        "evidence": physical,
                    },
                )
                route = api(
                    "PUT",
                    f"/control/routes/{device['id']}",
                    {
                        "authorityId": authority,
                        "channelId": channel_id,
                        "expectedRevision": None,
                        "reason": "Bind real fixture",
                        "routeSnapshot": physical,
                    },
                )
                api(
                    "POST",
                    f"/control/routes/{device['id']}/verify",
                    {
                        "expectedRevision": route["revision"],
                        "reason": "Verify actual unit and register",
                        "evidence": {"unitId": 1, "register": 11},
                    },
                )
                control = {
                    "expectedChannelId": channel_id,
                    "expectedDeviceId": device["id"],
                    "expectedConfigurationRevision": revision["applied_revision" if current_contract else "appliedRevision"],
                    "pointId": point["id"],
                    "value": 542,
                    "timeoutMs": 8000,
                    "idempotencyKey": str(uuid4()),
                }
                operation = api("POST", "/point/write", control)["operation_id"]
                until(
                    lambda: (
                        api("GET", f"/control/operations/{operation}")["operation"]["state"]
                        == "serviceAccepted"
                    ),
                    "Exact independent Modbus write echo",
                )
                changed = sample(542)
                database = data / "ng-gateway.db"
                before = database.stat()
                subprocess.run(
                    docker + ["stop", "--timeout", "12", container],
                    check=True,
                    stdout=subprocess.DEVNULL,
                    timeout=17,
                )
                assert (
                    subprocess.check_output(
                        docker + ["inspect", "--format", "{{.State.ExitCode}}", container], text=True
                    ).strip()
                    == "0"
                )
                subprocess.run(
                    docker + ["start", container], check=True, stdout=subprocess.DEVNULL, timeout=20
                )
                origin = health()
                token = login(password)
                after = database.stat()
                assert (after.st_dev, after.st_ino) == (before.st_dev, before.st_ino), (
                    "The bound SQLite file changed"
                )
                assert command("sha256sum", "bin/ng-gateway-bin").split()[0] == source
                records = [
                    row for row in api("GET", "/plugin/list") if row["pluginType"] == "phase01-reference-mqtt"
                ]
                assert [row["id"] for row in records] == [external_plugin["id"]]
                returned = sample(542)
                assert api("POST", "/point/write", control)["operation_id"] == operation
                raw = oracle_log.read_bytes().splitlines()
                writes = [json.loads(line) for line in raw if b'"function":6,' in line]
                assert [(row["address"], row["quantityOrValue"]) for row in writes] == [(11, 542)], writes
                broker_log = subprocess.check_output(
                    docker + ["logs", broker], stderr=subprocess.STDOUT, text=True, timeout=13
                )
                assert "Sending PUBACK to phase01-" in broker_log
                api("PUT", "/channel/change-status", {"id": channel_id, "status": 1})
                durable = api("GET", f"/control/operations/{operation}")["operation"]
                assert durable["state"] == "serviceAccepted"
                subprocess.run(
                    docker + ["stop", "--timeout", "12", container],
                    check=True,
                    stdout=subprocess.DEVNULL,
                    timeout=17,
                )
                candidate_container = container
                rollback = subprocess.check_output(
                    docker
                    + [
                        "create",
                        "--pull",
                        "never",
                        "--platform",
                        f"linux/{arch}",
                        *network,
                        "--mount",
                        f"type=bind,src={prior},dst=/app/data",
                        image,
                    ],
                    text=True,
                    timeout=25,
                ).strip()
                assert re.fullmatch(r"[0-9a-f]{64}", rollback)
                try:
                    subprocess.run(
                        docker + ["start", rollback], check=True, stdout=subprocess.DEVNULL, timeout=20
                    )
                    container = rollback
                    origin = health()
                    token = login(password)
                    assert command("sha256sum", "bin/ng-gateway-bin").split()[0] == source
                    assert (
                        command("sha256sum", "data/ng-gateway.db.identity/installation.json").split()[0]
                        == installation
                    )
                    assert [row["driverType"] for row in api("GET", "/driver/list")] == ["modbus"]
                    assert [row["pluginType"] for row in api("GET", "/plugin/list")] == ["thingsboard"]
                    assert api("GET", "/channel/list") == []
                    assert api("GET", "/northward-app/list") == []
                    post_rollback = oracle_log.read_bytes().splitlines()
                    assert sum(b'"function":6,' in line for line in post_rollback) == 1
                finally:
                    container = candidate_container
                    running = subprocess.check_output(
                        docker + ["inspect", "--format", "{{.State.Running}}", rollback],
                        text=True,
                        timeout=10,
                    ).strip()
                    if running == "true":
                        subprocess.run(
                            docker + ["stop", "--timeout", "12", rollback],
                            check=True,
                            stdout=subprocess.DEVNULL,
                            timeout=17,
                        )
                    retain_container_output(docker, rollback, work, f"{arch}-rollback")
                    subprocess.run(
                        docker + ["rm", rollback], check=True, stdout=subprocess.DEVNULL, timeout=12
                    )
                return {
                    "platform": f"linux/{arch}",
                    "image_config": image,
                    "host_sha256": source,
                    "host_run_id": candidate_container,
                    "installation_sha256": installation,
                    "installed": {
                        "southward": external_driver["checksum"],
                        "northward": external_plugin["checksum"],
                    },
                    "driver_duplicate_refused": True,
                    "driver_reference_observed": True,
                    "samples": [first, changed, returned],
                    "physical_writes": len(writes),
                    "broker_acknowledged": True,
                    "same_sqlite": True,
                    "operation_id": operation,
                    "same_operation_on_replay": True,
                    "rollback_run_id": rollback,
                    "restore_matched_installation": True,
                }
            finally:
                if native.poll() is None:
                    native.terminate()
                    native.wait(timeout=6)
    finally:
        running = subprocess.check_output(
            docker + ["inspect", "--format", "{{.State.Running}}", container], text=True, timeout=10
        ).strip()
        if running == "true":
            subprocess.run(
                docker + ["stop", "--timeout", "12", container],
                check=True,
                stdout=subprocess.DEVNULL,
                timeout=17,
            )
        retain_container_output(docker, container, work, f"{arch}-gateway")
        subprocess.run(docker + ["rm", container], check=True, stdout=subprocess.DEVNULL, timeout=12)


def anonymous_docker(work):
    """Keep local engine access separate from the user's registry credentials."""
    endpoint = subprocess.check_output(
        ["docker", "context", "inspect", "--format", "{{.Endpoints.docker.Host}}"], text=True, timeout=10
    ).strip()
    require(endpoint.startswith("unix://"), "The reference replay requires a local Docker engine")
    credentials = work / "docker"
    credentials.mkdir()
    return ["docker", "--config", str(credentials), "--host", endpoint]


def replay_images(docker, work, peer, broker_image, images, modules, *, version, commit=None):
    """Run both isolated hosts against the same independent broker implementation."""
    require(__debug__, "The SDK host replay requires enabled Python assertions")
    require(BROKER_IMAGE.fullmatch(broker_image), "Run the independent broker by image digest")
    configuration = work / "mosquitto.conf"
    configuration.write_text("listener 1883 0.0.0.0\nallow_anonymous true\npersistence false\nlog_type all\n")
    broker = subprocess.check_output(
        docker
        + [
            "run",
            "--rm",
            "--detach",
            "--publish",
            "127.0.0.1::1883",
            "--mount",
            f"type=bind,src={configuration},dst=/mosquitto/config/mosquitto.conf,readonly",
            broker_image,
        ],
        text=True,
        timeout=120,
    ).strip()
    require(re.fullmatch(r"[0-9a-f]{64}", broker), "Docker did not identify the owned broker")
    try:
        address = subprocess.check_output(
            docker + ["port", broker, "1883/tcp"], text=True, timeout=12
        ).strip()
        require(address.startswith("127.0.0.1:"), "The owned broker must publish on loopback")
        return [
            replay(docker, work, broker, int(address.rsplit(":", 1)[1]), peer, modules, arch, image, version, commit)
            for arch, image in sorted(images.items())
        ]
    finally:
        retain_container_output(docker, broker, work, "mqtt-peer")
        subprocess.run(
            docker + ["stop", "--timeout", "5", broker], check=True, stdout=subprocess.DEVNULL, timeout=12
        )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sdk-version", choices=("0.2.0", "0.3.0", "0.4.0"), required=True)
    parser.add_argument("--archive", type=Path, required=True)
    parser.add_argument("--index", required=True)
    parser.add_argument(
        "--modules",
        type=Path,
        required=True,
        help="Independent staging outputs under linux_arm64 and linux_amd64",
    )
    parser.add_argument("--modbus-peer", type=Path, required=True)
    parser.add_argument("--broker-image", required=True)
    args = parser.parse_args()
    try:
        with TemporaryDirectory(prefix="phase01-linux-sdk-journey-") as directory:
            work = Path(directory).resolve()
            docker = anonymous_docker(work)
            images = pin_images(args.archive.resolve(strict=True), args.index, docker)
            replays = replay_images(
                docker,
                work,
                args.modbus_peer.resolve(strict=True),
                args.broker_image,
                images,
                args.modules.resolve(strict=True),
                version=args.sdk_version,
            )
        for result in replays:
            print(json.dumps({"scope": "linux_staged_sdk_and_preinstallation_restore", **result}), flush=True)
    except (AssertionError, OSError, RuntimeError, ValueError, KeyError, subprocess.SubprocessError) as error:
        frame = traceback.extract_tb(error.__traceback__)[-1]
        detail = str(error) or type(error).__name__
        parser.exit(1, f"Linux SDK staging failed at {frame.name}:{frame.lineno}: {detail}\n")


if __name__ == "__main__":
    main()
