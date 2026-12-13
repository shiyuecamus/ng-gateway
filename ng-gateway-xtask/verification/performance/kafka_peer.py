"""Run the registered independent Kafka broker in a private loopback container."""

from contextlib import contextmanager
import json
import socket
import subprocess
from time import monotonic, sleep
from uuid import uuid4

from check import require
from performance.mapped_json import MAXIMUM_TOPIC_BYTES

IMAGE = "apache/kafka@sha256:9916d60eca5d599550e2c320230808fda342124ba550bb4ac4ea8591803262a0"
PORT = 39092


def kafka_command(owner, tool, *arguments, timeout=30, check=True, stdout=subprocess.PIPE):
    """Use the observer binary included with the exact pinned independent broker."""
    return subprocess.run(
        ["docker", "exec", owner, f"/opt/kafka/bin/kafka-{tool}.sh",
         "--bootstrap-server", "localhost:9092", *arguments],
        stdout=stdout, stderr=subprocess.PIPE, timeout=timeout, check=check,
    )


@contextmanager
def kafka_peer(*, restartable=False):
    """Own a resource-limited KRaft broker with no mounts or public listener."""
    owner = "ng-foundation-mapped-" + uuid4().hex
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        local_port = listener.getsockname()[1]
    environment = {
        "KAFKA_NODE_ID": "1",
        "KAFKA_PROCESS_ROLES": "broker,controller",
        "KAFKA_LISTENERS": f"PLAINTEXT://:9092,CONTROLLER://:9093,EXTERNAL://:{PORT}",
        "KAFKA_ADVERTISED_LISTENERS": f"PLAINTEXT://localhost:9092,EXTERNAL://127.0.0.1:{local_port}",
        "KAFKA_LISTENER_SECURITY_PROTOCOL_MAP": "CONTROLLER:PLAINTEXT,PLAINTEXT:PLAINTEXT,EXTERNAL:PLAINTEXT",
        "KAFKA_CONTROLLER_QUORUM_VOTERS": "1@localhost:9093",
        "KAFKA_CONTROLLER_LISTENER_NAMES": "CONTROLLER",
        "KAFKA_INTER_BROKER_LISTENER_NAME": "PLAINTEXT",
        "KAFKA_OFFSETS_TOPIC_REPLICATION_FACTOR": "1",
        "KAFKA_TRANSACTION_STATE_LOG_REPLICATION_FACTOR": "1",
        "KAFKA_TRANSACTION_STATE_LOG_MIN_ISR": "1",
        "KAFKA_GROUP_INITIAL_REBALANCE_DELAY_MS": "0",
        "KAFKA_NUM_PARTITIONS": "1",
        "KAFKA_LOG_RETENTION_HOURS": "1",
        "KAFKA_HEAP_OPTS": "-Xms256m -Xmx768m",
    }
    lifecycle = ["--rm"] if not restartable else [
        "--label", "io.ng-gateway.time-fixture=timestamp-semantics",
        "--health-cmd", "bash -c 'exec 3<>/dev/tcp/127.0.0.1/9092'",
        "--health-interval", "2s", "--health-timeout", "3s", "--health-retries", "30",
    ]
    started = subprocess.run(
        ["docker", "run", *lifecycle, "--detach", "--name", owner, "--label", "io.ng-gateway.foundation=mapped-json",
         "--cpus", "2", "--memory", "2g", "--publish", f"127.0.0.1:{local_port}:{PORT}",
         *(arg for item in environment.items() for arg in ("--env", "=".join(item))), IMAGE],
        capture_output=True, check=True, timeout=90, text=True,
    )
    identity = started.stdout.strip()
    try:
        details = json.loads(subprocess.check_output(["docker", "inspect", identity], timeout=15))[0]
        require(details["Config"]["Image"] == IMAGE and details["Config"]["Labels"]["io.ng-gateway.foundation"] == "mapped-json"
                and details["NetworkSettings"]["Ports"][f"{PORT}/tcp"] ==
                [{"HostIp": "127.0.0.1", "HostPort": str(local_port)}],
                "The actual broker does not have the registered image or private loopback binding")
        deadline = monotonic() + 80
        while True:
            ready = kafka_command(identity, "topics", "--list", timeout=15, check=False)
            if ready.returncode == 0:
                break
            require(monotonic() < deadline, "The independent Kafka broker did not start")
            sleep(1)
        yield identity, f"127.0.0.1:{local_port}", details["Image"]
    finally:
        if restartable:
            subprocess.run(["docker", "rm", "--force", "--volumes", identity], capture_output=True, check=True, timeout=30)
        else:
            subprocess.run(["docker", "stop", "--time", "15", identity], capture_output=True, check=True, timeout=25)


def topics(owner, prefix, action):
    """Prepare or retire the two exact route topics without changing the broker configuration."""
    for route in ("a", "b"):
        arguments = ("--partitions", "1", "--replication-factor", "1") if action == "create" else ()
        kafka_command(owner, "topics", "--" + action, "--topic", prefix + "-" + route, *arguments)


def read_topic(owner, topic, path):
    """Read all committed payload bytes through the independent Kafka client."""
    offsets = kafka_command(owner, "get-offsets", "--topic", topic, "--time", "-1").stdout.decode().splitlines()
    expected = topic + ":0:"
    require(len(offsets) == 1 and offsets[0].startswith(expected), "The broker omitted the independent partition offset")
    records = int(offsets[0].removeprefix(expected))
    require(0 < records <= 20_000, "The observed Kafka end offset is out of range")
    with path.open("xb") as stream:
        result = kafka_command(owner, "console-consumer", "--topic", topic, "--from-beginning",
                               "--max-messages", str(records), "--timeout-ms", "15000",
                               timeout=25, stdout=stream)
    require(path.stat().st_size <= MAXIMUM_TOPIC_BYTES and
            f"Processed a total of {records} messages".encode() in result.stderr.splitlines(),
            "The independent Kafka client did not read every committed record")
