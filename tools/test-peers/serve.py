"""Supervise the real stations in a Linux container without changing test fixtures."""

from contextlib import ExitStack
import json
from pathlib import Path
import selectors
import signal
import socket
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parent
STATUS = Path("/tmp/peer-listeners.json")


def listeners():
    """Observe listening sockets without consuming a connection or perturbing a test."""
    rows = Path("/proc/net/tcp").read_text().splitlines()[1:]
    return {row.split()[1] for row in rows if row.split()[3] == "0A"}


def endpoint(ip, port):
    return f"{socket.inet_aton(ip)[::-1].hex().upper()}:{port:04X}"


def stop(process):
    if process.stdin:
        process.stdin.close()
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=2)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def launch(stack, children, args, cwd, **kwargs):
    process = subprocess.Popen(args, cwd=cwd, stdin=kwargs.pop("stdin", subprocess.PIPE), **kwargs)
    stack.callback(stop, process)
    children.append(process)
    return process


def modbus_port(process):
    with selectors.DefaultSelector() as poll:
        poll.register(process.stdout, selectors.EVENT_READ)
        if not poll.select(timeout=10):
            raise TimeoutError("libmodbus did not announce its listener")
    return int(json.loads(process.stdout.readline())["port"])


def stations(pki):
    yield "modbus", 15020, ["./modbus-driver-peer"]
    yield "iec104", 12404, ["./iec104-reference_peer", "12404", "1"]
    yield "iec104", 12405, ["./iec104-interrogation_peer", "12405", "1"]
    yield "s7", 11102, ["./snap7-peer", "11102"]
    yield "dnp3", 20000, ["./opendnp3-peer", "20000"]
    yield "iec61850", 10102, ["./reports", "10102", "1000", "0", "0"]
    yield "iec61850", 10378, ["./engineering_tls", "ed21", "10378", "no-data-reference",
        pki / "server.crt", pki / "server.key", pki / "ca.crt", pki / "ca.crl"]
    yield "opcua", 14840, ["./subscription_secure", "14840", "1000", "0", "0",
        pki / "server.der", pki / "server-key.der", pki / "ca.crt", pki / "ca.crl"]
    yield "ethernet-ip", 44818, ["./cip-counted-peer", "--plc=ControlLogix", "--path=1,0",
        "--port=44818", "--tag=Counter:DINT[1]", "--tag=Text:STRING[1]"]
    yield "ethernet-ip", 44819, ["./sdk/dotnet", "./artifacts/TemplatePeer.dll", "44819"]
    for frame, port in [("3e", 15000), ("4e", 15001)]:
        yield "mc", port, ["./venv/bin/python", "-IBu", "./vendor_peer.py",
                          "--frame", frame, "--port", str(port)]


def serve():
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    address = socket.gethostbyname(socket.gethostname())
    children = []
    required = set()
    with ExitStack() as stack:
        tmp = stack.enter_context(tempfile.TemporaryDirectory())
        pki = Path(tmp) / "pki"
        if (ROOT / "iec61850").exists() or (ROOT / "opcua").exists():
            subprocess.run(["sh", ROOT / "generate-pki.sh", pki], check=True, timeout=30)
            print(f"Temporary client credentials in {pki}")
        for family, port, args in stations(pki):
            cwd = ROOT / family
            if not cwd.is_dir():
                continue
            # The Modbus fixture chooses a free port and writes diagnostics on every request.
            if family == "modbus":
                process = launch(stack, children, args, cwd, stdout=subprocess.PIPE, bufsize=0)
                local = modbus_port(process)
                launch(stack, children, ["cat"], cwd, stdin=process.stdout)
            else:
                launch(stack, children, args, cwd)
                local = port
            required.add(endpoint("127.0.0.1", local))
            # Keep the original loopback listeners and expose only the container interface.
            launch(stack, children, ["socat", f"TCP4-LISTEN:{port},bind={address},reuseaddr,fork",
                                      f"TCP4:127.0.0.1:{local}"], cwd)
            required.add(endpoint(address, port))
        if not children:
            raise RuntimeError("No test peers installed")
        STATUS.write_text(json.dumps(sorted(required)))
        stack.callback(STATUS.unlink, missing_ok=True)
        while True:
            for child in children:
                if child.poll() is not None:
                    raise RuntimeError(f"{child.args[0]} exited with {child.returncode}")
            time.sleep(0.25)


if __name__ == "__main__":
    if sys.argv[1:] == ["health"]:
        sys.exit(0 if STATUS.is_file() and set(json.loads(STATUS.read_text())) <= listeners() else 1)
    serve()
