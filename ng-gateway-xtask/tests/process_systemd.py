#!/usr/bin/env python3.13
"""Qualify the installed notification protocol against an isolated Linux user service manager."""
import argparse
import configparser
import hashlib
import json
import os
from pathlib import Path
import signal
import shutil
import socket
import sqlite3
import subprocess
from tempfile import TemporaryDirectory
import time
from http.client import HTTPConnection, HTTPException
from uuid import uuid4


def run(*argv, timeout=100, **options):
    return subprocess.run(argv, check=True, capture_output=True, text=True, timeout=timeout, **options).stdout.strip()


def wait_for(probe, seconds, label):
    until = time.monotonic() + seconds
    while time.monotonic() < until:
        result = probe()
        if result:
            return result
        time.sleep(0.1)
    raise TimeoutError(label)


def digest(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def unit_policy(unit_file):
    policy = configparser.ConfigParser(interpolation=None, strict=False)
    policy.optionxform = str
    policy.read(unit_file)
    keys = ("Type", "NotifyAccess", "WatchdogSec", "TimeoutStartSec", "TimeoutStopSec", "KillMode", "Restart", "RestartSec")
    properties = {key: policy["Service"][key] for key in keys}
    if properties["Type"] != "notify" or properties["NotifyAccess"] != "main":
        raise ValueError("Installed unit does not require readiness notification from the real main process")
    return properties


def install(host, validator, work, *, env=None):
    with socket.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        port = reservation.getsockname()[1]
    config = work / "gateway.toml"
    config.write_text(f'[general]\nruntime_dir={json.dumps(str(work))}\n[general.engineering]\n'
                      f'validator_path={json.dumps(str(validator))}\n[web]\nhost="127.0.0.1"\nport={port}\n[web.ui]\nenabled=false\n')
    run(str(host), "--init-empty", "--config", str(config), cwd=work, env=env)
    return port, config, work / "data/ng-gateway.db"


def properties_for(name, *keys):
    output = run("systemctl", "--user", "show", name, "--property=" + ",".join(keys))
    return dict(line.split("=", 1) for line in output.splitlines())


def original_pid(run_state, host):
    pid = int(run_state["MainPID"])
    if pid <= 1:
        return None
    try:
        return pid if (Path("/proc") / str(pid) / "exe").samefile(host) else None
    except FileNotFoundError:
        return None


def probe(port, kind):
    """Contact only the owned loopback socket, regardless of inherited proxy settings."""
    connection = HTTPConnection("127.0.0.1", port, timeout=2)
    try:
        connection.request("GET", f"/health/{kind}")
        with connection.getresponse() as response:
            return response.status == 200 and response.read(3) == b"OK"
    except (OSError, HTTPException):
        return False
    finally:
        connection.close()


def records(database):
    with sqlite3.connect(f"{database.as_uri()}?mode=ro", uri=True) as db:
        return db.execute("SELECT slot,run_id,publication_wakes FROM gateway_run ORDER BY slot").fetchall()


def cleanup(name):
    # Use the generated unit name for every operation owned by this fixture.
    for action in ("stop", "reset-failed"):
        subprocess.run(["systemctl", "--user", action, name], capture_output=True, timeout=100, check=False)


def exercise(host, unit_file, validator, work, *, stop_for_watchdog=False):
    properties = unit_policy(unit_file)
    port, config, database = install(host, validator, work)
    name = f"ng-lifecycle-{uuid4().hex}.service"
    ctl = ("systemctl", "--user")
    observed = ("MainPID", "ActiveState", "SubState", "NRestarts", "WatchdogTimestampMonotonic",
                "WatchdogUSec", "TimeoutStartUSec", "TimeoutStopUSec", "Result", "Type", "NotifyAccess")

    def state():
        return properties_for(name, *observed)

    def threads(pid):
        names = {}
        for task in (Path("/proc") / str(pid) / "task").iterdir():
            try:
                value = (task / "comm").read_text().strip()
            except FileNotFoundError:
                continue
            names[value] = names.get(value, 0) + 1
        status = (Path("/proc") / str(pid) / "status").read_text().splitlines()
        return {"threads": names, "memory": {key: value.strip() for line in status if ":" in line
                for key, value in [line.split(":", 1)] if key in {"VmRSS", "VmHWM", "VmStk", "VmSize"}}}

    try:
        run("systemd-run", "--user", "--unit=" + name, "--working-directory=" + str(work),
            *("--property=" + key + "=" + value for key, value in properties.items()),
            "--", str(host), "--config", str(config))
        first = state()
        pid = original_pid(first, host)
        if not (pid and first["ActiveState"] == "active" and first["SubState"] == "running" and probe(port, "ready")):
            raise ValueError(f"Systemd readiness and the HTTP owner disagree: {first}, owned pid={pid}")
        baseline = records(database)
        inode = database.stat().st_ino
        footprint = threads(pid)
        start_pulse = int(first["WatchdogTimestampMonotonic"])
        def pulse():
            value = state()
            return value if int(value["WatchdogTimestampMonotonic"]) > start_pulse else None
        next_pulse = wait_for(pulse, 30, "The notified service never sent another real watchdog pulse")
        if original_pid(next_pulse, host) != pid or not probe(port, "live"):
            raise ValueError("The pulse belongs to another instance")
        interruption = signal.SIGSTOP if stop_for_watchdog else signal.SIGKILL
        os.kill(pid, interruption)
        watchdog_failure = None
        if stop_for_watchdog:
            def watchdog_result():
                value = state()
                return value if value["Result"] == "watchdog" else None
            watchdog_failure = wait_for(watchdog_result, 45, "Systemd did not enforce the original watchdog")

        def replaced():
            value = state()
            if value["ActiveState"] != "active" or int(value["NRestarts"]) != 1:
                return None
            replacement = original_pid(value, host)
            return value if replacement and replacement != pid else None

        restarted = wait_for(replaced, 90, "The installed Restart policy did not recover the private service")
        if not probe(port, "ready"):
            raise ValueError("Replacement service is not ready")
        recent = records(database)
        if not (len(baseline) == 1 and len(recent) == 2 and recent[0][1] != baseline[0][1]
                and recent[1][1:] == (baseline[0][1], None) and database.stat().st_ino == inode):
            raise ValueError("SQLite does not retain the unconfirmed killed run")
        run(*ctl, "stop", name)
        receipt = json.loads((work / "data/ng-gateway.db.last-exit.json").read_bytes())
        if receipt["run_id"] != recent[0][1] or receipt["outcome"] != "clean":
            raise ValueError("Systemd stop lost the replacement run's post-runtime retirement receipt")
        return {"service": name, "manager": run("systemctl", "--version").splitlines()[0],
                "unit_sha256": digest(unit_file), "host_sha256": digest(host), "properties": properties,
                "first": first, "subsequent_pulse": next_pulse, "restarted": restarted,
                "prior_run": recent[1][1], "exit_receipt": receipt, "process": footprint,
                "database_inode": inode, "interruption": interruption.name, "watchdog_failure": watchdog_failure}
    finally:
        cleanup(name)


def verify_deadline(host, unit_file, validator, work, *, startup):
    properties = unit_policy(unit_file)
    properties["Restart"] = "no"
    port, config, database = install(host, validator, work)
    inode = database.stat().st_ino
    name = f"ng-lifecycle-limit-{uuid4().hex}.service"
    recovery = f"ng-lifecycle-recovery-{uuid4().hex}.service"
    keys = ("MainPID", "ActiveState", "SubState", "TimeoutStartUSec", "TimeoutStopUSec", "WatchdogUSec",
            "Result", "ExecMainCode", "ExecMainStatus")

    def start(expected_name, *, overrides=None, notification=None):
        command = [str(host), "--config", str(config)]
        if notification:
            command = ["/usr/bin/env", "NOTIFY_SOCKET=" + str(notification), *command]
        effective = properties | (overrides or {})
        requested = time.monotonic()
        run("systemd-run", "--user", "--no-block", "--unit=" + expected_name,
            "--working-directory=" + str(work),
            *("--property=" + key + "=" + value for key, value in effective.items()), "--", *command)
        return requested

    def owned(name, state):
        view = properties_for(name, *keys)
        return view if view["ActiveState"] == state and original_pid(view, host) else None

    def ended():
        view = properties_for(name, *keys)
        return view if view["ActiveState"] == "failed" else None

    watcher = None
    try:
        details = {}
        if startup:
            notification = work / "observe.sock"
            watcher = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
            watcher.bind(str(notification))
            watcher.settimeout(15)
            began = start(name, notification=notification)
            owner = wait_for(lambda: owned(name, "activating"), 10, "Starting Gateway PID is absent")
            messages = []
            deadline = time.monotonic() + 20
            while not any("READY=1" in message.splitlines() for message in messages):
                if time.monotonic() >= deadline:
                    raise TimeoutError("Gateway did not send READY to the private observer")
                messages.append(watcher.recv(8192).decode())
            if not probe(port, "ready") or properties_for(name, "ActiveState")["ActiveState"] != "activating":
                raise ValueError("The READY fixture did not retain the actual systemd startup boundary")
            details["unforwarded_notifications"] = messages
        else:
            start(name, overrides={"KillSignal": "SIGPIPE"})
            owner = wait_for(lambda: owned(name, "active"), 15, "Active Gateway PID is absent")
            status = (Path("/proc") / owner["MainPID"] / "status").read_text().splitlines()
            ignored = next(line.split()[1] for line in status if line.startswith("SigIgn:"))
            if not (int(ignored, 16) & (1 << (signal.SIGPIPE - 1)) and probe(port, "ready")):
                raise ValueError("The real Gateway did not retain the fixture's ignored stop signal")
            details["ignored_signals"] = ignored
            began = time.monotonic()
            run("systemctl", "--user", "--no-block", "stop", name)
        result = wait_for(ended, 105, "Systemd did not enforce the configured service deadline")
        elapsed = time.monotonic() - began
        if (result["TimeoutStartUSec"], result["TimeoutStopUSec"], result["WatchdogUSec"]) != ("1min 30s", "1min 30s", "30s"):
            raise ValueError(f"The actual manager configured different limits: {result}")
        if result["Result"] != "timeout" or not 89 <= elapsed <= 105:
            raise ValueError(f"The observed deadline was {elapsed:.2f}s with manager result {result}")
        first = records(database)
        if len(first) != 1:
            raise ValueError("The deadline fixture lost its original Gateway run")
        if not startup:
            if int(result["ExecMainStatus"]) != signal.SIGKILL:
                raise ValueError(f"Systemd stopped the unresponsive Gateway without its forced signal: {result}")
            start(recovery)
            replacement = wait_for(lambda: owned(recovery, "active"), 15, "Recovery Gateway PID is absent")
            current = records(database)
            if len(current) != 2 or current[1][1:] != (first[0][1], None) or database.stat().st_ino != inode:
                raise ValueError("The recovered Gateway lost the original SQLite identity or failed run")
            run("systemctl", "--user", "stop", recovery, timeout=95)
            receipt = json.loads((database.parent / "ng-gateway.db.last-exit.json").read_bytes())
            if receipt["run_id"] != current[0][1] or receipt["outcome"] != "clean":
                raise ValueError("The replacement Gateway did not retire cleanly")
            details.update(replacement=replacement, rows=current, retirement=receipt)
        return {"owner": owner, "deadline": result, "seconds": elapsed, "database_inode": inode, "original_rows": first,
                "host_sha256": digest(host), "validator_sha256": digest(validator), "unit_sha256": digest(unit_file),
                "manager": run("systemctl", "--version").splitlines()[0], **details}
    finally:
        if watcher is not None:
            watcher.close()
        cleanup(recovery)
        cleanup(name)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("host", "unit", "validator", "output"):
        parser.add_argument("--" + key, required=True, type=Path)
    parser.add_argument("--case", choices=("lifecycle", "watchdog", "startup-deadline", "shutdown-deadline"),
                        default="lifecycle")
    args = parser.parse_args()
    with TemporaryDirectory(prefix="ng-lifecycle-systemd-") as directory:
        work = Path(directory)
        # Run actual Linux executables from the guest filesystem. The source can be a shared mount.
        host, validator = work / "ng-gateway-bin", work / "xmllint"
        for src, dest in ((args.host, host), (args.validator, validator)):
            shutil.copyfile(src.resolve(strict=True), dest)
            dest.chmod(0o500)
            if digest(dest) != digest(src):
                raise ValueError("The installed Linux executable changed during transfer")
        inputs = (host, args.unit.resolve(strict=True), validator, work)
        if args.case in ("startup-deadline", "shutdown-deadline"):
            result = verify_deadline(*inputs, startup=args.case == "startup-deadline")
        else:
            result = exercise(*inputs, stop_for_watchdog=args.case == "watchdog")
        result["case"] = args.case
        result["validator_sha256"] = digest(validator)
    with args.output.open("x") as output:
        json.dump(result, output, indent=2)
        output.write("\n")


if __name__ == "__main__":
    main()
