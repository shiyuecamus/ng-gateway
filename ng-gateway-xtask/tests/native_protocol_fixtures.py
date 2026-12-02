"""Own the signed IEC 61850 material and independent MQTT acknowledgement fixtures."""

import json
import re
import select
import subprocess
import sys
import time
from contextlib import contextmanager
from pathlib import Path

MOSQUITTO = "docker.io/library/eclipse-mosquitto@sha256:49175e3b4f7609389193c86525f3f235b236b0843cae27960a62fad6649eeebf"
RELAY = Path(__file__).resolve().with_name("mqtt_ack_relay.py")
MATERIAL_OWNER = "retain_signed_fixture_through_native_material_verification"


@contextmanager
def mosquitto(directory):
    """Publish an independently built broker only on a dynamically assigned loopback port."""
    directory.mkdir()
    endpoint = subprocess.check_output(
        ["docker", "context", "inspect", "--format", "{{.Endpoints.docker.Host}}"],
        text=True,
        timeout=10,
    ).strip()
    if not endpoint.startswith("unix://"):
        raise ValueError("The native MQTT test requires a local Docker engine")
    credentials = directory / "docker"
    credentials.mkdir()
    configuration = directory / "mosquitto.conf"
    configuration.write_text("listener 1883 0.0.0.0\nallow_anonymous true\npersistence false\n")
    docker = ["docker", "--config", str(credentials), "--host", endpoint]
    container_config = "/tmp/ng-gateway-phase01-mosquitto.conf"
    broker = subprocess.check_output(
        docker
        + [
            "create",
            "--publish",
            "127.0.0.1::1883",
            MOSQUITTO,
            "mosquitto",
            "-c",
            container_config,
        ],
        text=True,
        timeout=120,
    ).strip()
    if not re.fullmatch(r"[0-9a-f]{64}", broker):
        raise ValueError("Docker did not identify the owned Mosquitto broker")
    try:
        subprocess.run(docker + ["cp", str(configuration), f"{broker}:{container_config}"], check=True, timeout=10)
        subprocess.run(docker + ["start", broker], stdout=subprocess.DEVNULL, check=True, timeout=10)
        address = subprocess.check_output(
            docker + ["port", broker, "1883/tcp"], text=True, timeout=10
        ).strip()
        if not re.fullmatch(r"127\.0\.0\.1:[1-9][0-9]{0,4}", address):
            raise ValueError("The owned Mosquitto broker is missing its loopback port")
        ready = docker + ["exec", broker, "mosquitto_pub", "-h", "127.0.0.1", "-q", "1", "-t", "phase01-ready", "-n"]
        deadline = time.monotonic() + 5
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("The owned Mosquitto broker did not acknowledge the readiness publish")
            ready_result = subprocess.run(ready, capture_output=True, timeout=remaining, check=False)
            if ready_result.returncode == 0:
                break
            time.sleep(min(0.1, max(0, deadline - time.monotonic())))
        yield int(address.rsplit(":", 1)[1])
    finally:
        try:
            subprocess.run(
                docker + ["stop", "--timeout", "5", broker], stdout=subprocess.DEVNULL, check=True, timeout=12
            )
        finally:
            subprocess.run(docker + ["rm", "--force", broker], stdout=subprocess.DEVNULL, check=True, timeout=10)


@contextmanager
def held_puback(directory, broker_port):
    """Connect the native client to the real broker with the original PUBACK held."""
    seen, release = directory / "publish-seen", directory / "release-puback"
    command = [
        sys.executable,
        "-B",
        str(RELAY),
        "--broker-port",
        str(broker_port),
        "--seen",
        str(seen),
        "--release",
        str(release),
    ]
    with subprocess.Popen(command, stdout=subprocess.PIPE) as relay:
        try:
            readable, _, _ = select.select([relay.stdout], [], [], 5)
            if not readable:
                raise TimeoutError("The owned MQTT relay did not bind on loopback")
            report = json.loads(relay.stdout.readline())
            port = report["port"]
            if report["broker_port"] != broker_port or type(port) is not int or not 0 < port < 65536:
                raise ValueError("The MQTT relay announced an invalid endpoint")
            yield {
                "NG_PHASE01_THINGSBOARD_MQTT_PORT": str(port),
                "NG_PHASE01_MQTT_PUBLISH_SEEN": str(seen),
                "NG_PHASE01_MQTT_RELEASE_PUBACK": str(release),
            }
            if not (seen.is_file() and len(seen.read_bytes()) == 2 and release.is_file()):
                raise ValueError("The native test did not observe and release the original broker PUBACK")
        finally:
            relay.terminate()
            try:
                status = relay.wait(timeout=5)
            except subprocess.TimeoutExpired:
                relay.kill()
                raise
            if status != 0:
                raise ValueError(f"The owned MQTT relay exited {status}")


@contextmanager
def signed_material(directory, executable, environment):
    """Run the current driver's real Rust test owner until the Core consumer retires."""
    directory.mkdir(mode=0o700)
    cases = subprocess.check_output(
        [executable, MATERIAL_OWNER, "--list", "--format", "terse"], text=True, timeout=10
    ).splitlines()
    matches = [row.removesuffix(": test") for row in cases if row.endswith(f"::{MATERIAL_OWNER}: test")]
    if len(matches) != 1:
        raise ValueError("The current IEC 61850 test binary omitted the signed material owner")
    environment = {**environment, "TMPDIR": str(directory), "NG_PHASE01_MMS_FIXTURE_ROOT": str(directory)}
    command = [executable, matches[0], "--exact", "--ignored", "--show-output", "--test-threads=1"]
    with (
        (directory / "owner.log").open("xb") as log,
        subprocess.Popen(command, env=environment, stdout=log, stderr=subprocess.STDOUT) as owner,
    ):
        material = directory / "policy.json"
        try:
            deadline = time.monotonic() + 10
            while not material.is_file() and owner.poll() is None and time.monotonic() < deadline:
                time.sleep(0.02)
            if not material.is_file():
                raise ValueError("The actual signed material fixture did not become ready")
            key = Path(json.loads(material.read_bytes())["privateKey"]["path"]).resolve(strict=True)
            if not key.is_relative_to(directory) or key.stat().st_mode & 0o777 != 0o600:
                raise ValueError("The signed fixture key is outside its owned directory or permissions")
            yield environment
        finally:
            (directory / "retire").touch()
            try:
                status = owner.wait(timeout=6)
            except subprocess.TimeoutExpired:
                owner.kill()
                raise
            if (
                status != 0
                or b"OBSERVED_NATIVE_MMS_SIGNED_FIXTURE_RETIRED" not in (directory / "owner.log").read_bytes()
            ):
                raise ValueError("The actual signed material fixture did not retire cleanly")
    if key.exists():
        raise ValueError("The signed material owner left its temporary key behind")
