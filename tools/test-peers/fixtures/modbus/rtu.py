"""Connect an owned serial test client to libmodbus without interpreting its frames."""

from contextlib import ExitStack
import errno
import hashlib
import json
import os
from pathlib import Path
from select import select
import signal
import subprocess
import sys
import tty


def _check_native(binary: Path, digest: str) -> None:
    if binary != Path(__file__).resolve().with_name("modbus-driver-peer") or binary.is_symlink():
        raise ValueError("Expected the paired Modbus reference binary")
    with binary.open("rb") as source:
        if hashlib.file_digest(source, "sha256").hexdigest() != digest:
            raise ValueError("Modbus reference digest mismatch")


def _pair(stack: ExitStack):
    master, slave = os.openpty()
    master = stack.enter_context(os.fdopen(master, "r+b", buffering=0))
    slave = stack.enter_context(os.fdopen(slave, "r+b", buffering=0))
    tty.setraw(slave)
    return master, slave


def _record(stream) -> dict:
    line = stream.readline(1025)
    if len(line) > 1024 or not line.endswith(b"\n"):
        raise ValueError("Missing or truncated libmodbus status")
    return json.loads(line)


def _relay(driver, peer, held, stream, owner):
    """Linux needs two PTYs. Opening /dev/fd/0 would allocate a new master."""
    for fd in (driver, peer):
        os.set_blocking(fd.fileno(), False)
    pending = {driver: b"", peer: b""}
    while os.getppid() == owner:
        readers = [stream]
        writers = []
        for src, dst in ((driver, peer), (peer, driver)):
            if pending[dst]:
                writers.append(dst)
            else:
                readers.append(src)
        readable, writable, _ = select(readers, writers, [], 0.1)
        for dst in writable:
            written = dst.write(pending[dst])
            if written is not None:
                pending[dst] = pending[dst][written:]
        for src, dst in ((driver, peer), (peer, driver)):
            if src not in readable:
                continue
            try:
                data = src.read(512)
            except OSError as error:
                if error.errno != errno.EIO:
                    raise
                data = b""
            if data == b"":
                if src is peer or not held.closed or any(pending.values()):
                    raise RuntimeError("Incomplete serial exchange")
                return
            if data:
                # Until the first write the client may not have opened its slave yet.
                if src is driver:
                    held.close()
                pending[dst] = data
        if stream in readable:
            yield _record(stream)
    raise RuntimeError("Serial test owner exited")


def _supervise(binary: Path, digest: str) -> None:
    owner = os.getppid()
    _check_native(binary, digest)
    signal.alarm(5)
    with ExitStack() as stack:
        driver, held = _pair(stack)
        darwin = sys.platform == "darwin"
        if darwin:
            # Darwin duplicates the master's file description on open("/dev/fd/0").
            device, source = "/dev/fd/0", driver
        else:
            peer, slave = _pair(stack)
            device, source = os.ttyname(slave.fileno()), subprocess.DEVNULL
        child = subprocess.Popen(
            [binary, "rtu", device], stdin=source, stdout=subprocess.PIPE, env={}, bufsize=0
        )
        try:
            stream = stack.enter_context(child.stdout)
            ready = _record(stream)
            if ready != {"fixture": "modbus-driver-reference", "library": "3.2.0",
                         "mode": "rtu", "ready": True} or _record(stream) != {"active": 1}:
                raise RuntimeError("libmodbus RTU failed to start")
            print(json.dumps(dict(ready, serial=os.ttyname(held.fileno()))), flush=True)
            print('{"active":1}', flush=True)
            if darwin:
                driver.close()
                if os.read(0, 1) != b"\n":
                    raise RuntimeError("Missing Darwin serial-open acknowledgement")
                held.close()
            else:
                slave.close()
            signal.alarm(120)
            reads = writes = last = 0
            events = None if darwin else _relay(driver, peer, held, stream, owner)
            while os.getppid() == owner:
                if darwin:
                    if not select([stream], [], [], 0.1)[0]:
                        continue
                    row = _record(stream)
                    if "active" in row:
                        break
                else:
                    row = next(events, None)
                    if row is None:
                        driver.close()
                        peer.close()
                        row = _record(stream)
                        break
                if 1 <= row["function"] <= 4:
                    reads += 1
                elif row["function"] in (5, 6, 15, 16):
                    writes += 1
                else:
                    raise ValueError("Unexpected function in libmodbus status")
                if (reads + writes > 1024 or row["atNs"] <= last
                        or (row["reads"], row["writes"]) != (reads, writes)):
                    raise ValueError("Unexpected libmodbus request sequence")
                last = row["atNs"]
                print(json.dumps(row), flush=True)
            else:
                raise RuntimeError("Serial test owner exited")
            if not last or row != {"active": 0, "reads": reads, "writes": writes}:
                raise RuntimeError("Incomplete libmodbus status")
            if child.wait(timeout=3) or stream.read(1):
                raise RuntimeError("Unexpected libmodbus exit or trailing output")
        finally:
            signal.alarm(0)
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()
                    raise
    _check_native(binary, digest)
    print(json.dumps(dict(row, peer_exit_code=0, pty_closed=True)), flush=True)


def _cancel(signum, _frame):
    raise RuntimeError(f"Serial bridge cancelled by signal {signum}")


if __name__ == "__main__":
    if len(sys.argv) != 4 or sys.argv[1] != "rtu":
        raise SystemExit("usage: modbus-rtu rtu /path/to/modbus-driver-peer SHA256")
    signal.signal(signal.SIGTERM, _cancel)
    signal.signal(signal.SIGALRM, _cancel)
    _supervise(Path(sys.argv[2]), sys.argv[3])
