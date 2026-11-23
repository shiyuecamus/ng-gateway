"""Connect the real serial adapter to independent native libmodbus over owned PTYs."""
import errno
import json
import os
import pty
import selectors
import signal
import subprocess
import sys
import tty


def darwin_peer(executable):
    # Darwin /dev/fd duplicates the existing master, so libmodbus can open it directly.
    master, slave = pty.openpty()
    tty.setraw(slave)
    with subprocess.Popen(
        [executable, "rtu", f"/dev/fd/{master}"],
        pass_fds=(master,),
        stdout=subprocess.PIPE,
    ) as child:
        os.close(master)
        try:
            ready = json.loads(child.stdout.readline())
            ready["serial"] = os.ttyname(slave)
            print(json.dumps(ready), flush=True)
            # Hold the slave only until the driver opens it, then let driver close retire the peer.
            if sys.stdin.buffer.read(1) != b"\n":
                return 1
        finally:
            os.close(slave)
        for line in child.stdout:
            sys.stdout.buffer.write(line)
            sys.stdout.buffer.flush()
        return child.wait()


if sys.platform == "darwin":
    sys.exit(darwin_peer(sys.argv[1]))

master_peer, slave_peer = pty.openpty()
master_driver, slave_driver = pty.openpty()
tty.setraw(slave_peer)
tty.setraw(slave_driver)
process = subprocess.Popen(
    [sys.argv[1], "rtu", os.ttyname(slave_peer)],
    stdout=subprocess.PIPE,
    stderr=sys.stderr,
)


def stop(signum, _frame):
    process.terminate()
    process.wait(timeout=3)
    sys.exit(0 if signum == signal.SIGTERM else 1)


signal.signal(signal.SIGTERM, stop)
signal.signal(signal.SIGINT, stop)
ready = json.loads(process.stdout.readline())
ready["serial"] = os.ttyname(slave_driver)
print(json.dumps(ready), flush=True)
os.close(slave_peer)
os.close(slave_driver)
selector = selectors.DefaultSelector()
selector.register(master_peer, selectors.EVENT_READ, master_driver)
selector.register(master_driver, selectors.EVENT_READ, master_peer)
selector.register(process.stdout, selectors.EVENT_READ, None)
driver_observed = False
while process.poll() is None:
    for event, _mask in selector.select(timeout=0.05):
        if event.data is None:
            line = process.stdout.readline()
            if line:
                sys.stdout.buffer.write(line)
                sys.stdout.buffer.flush()
            continue
        try:
            data = os.read(event.fd, 512)
            if not data:
                continue
            if event.fd == master_driver:
                driver_observed = True
            offset = 0
            while offset < len(data):
                offset += os.write(event.data, data[offset:])
        except OSError as error:
            if error.errno != errno.EIO:
                raise
            if event.fd == master_driver and driver_observed:
                selector.unregister(master_driver)
                selector.unregister(master_peer)
                os.close(master_driver)
                os.close(master_peer)
    # The child owns the final native active=0 report after actual serial descriptor closure.
for line in process.stdout:
    sys.stdout.buffer.write(line)
sys.stdout.buffer.flush()
sys.exit(process.wait())
