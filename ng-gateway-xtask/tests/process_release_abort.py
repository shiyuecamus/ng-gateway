#!/usr/bin/env python3
"""Verify the normal Release and an isolated panic build against the same SQLite file."""

import argparse
import json
import os
from pathlib import Path
import signal
import subprocess
import time

from process_systemd import digest, install, probe, records, wait_for


def check(condition, message):
    if not condition:
        raise ValueError(message)


def run_host(host, port, config, root, label, database, env, *, abort=False):
    output, errors = root / f"{label}.stdout", root / f"{label}.stderr"
    started = time.monotonic_ns()
    with output.open("xb") as stdout, errors.open("xb") as stderr:
        process = subprocess.Popen([host, "--config", config], cwd=root, env=env, stdout=stdout, stderr=stderr)
        try:
            def ready():
                check(process.poll() is None, f"{label} exited before readiness: {process.returncode}")
                return probe(port, "ready")

            wait_for(ready, 25, f"{label} did not become ready")
            rows = records(database)
            if abort:
                (root / "allow-abort").touch(exist_ok=False)
            else:
                process.send_signal(signal.SIGTERM)
            status = process.wait(timeout=35)
        finally:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=10)
    result = {"pid": process.pid, "exit": status, "ready": True, "readback": rows,
              "started_ns": started, "stopped_ns": time.monotonic_ns(), "executable_sha256": digest(host),
              "stdout_sha256": digest(output), "stderr_sha256": digest(errors)}
    (root / f"{label}.json").write_text(json.dumps(result, indent=2) + "\n")
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("host", "fault", "validator", "output"):
        parser.add_argument(f"--{name}", type=Path, required=True)
    args = parser.parse_args()
    normal, fault, validator = (p.resolve(strict=True) for p in (args.host, args.fault, args.validator))
    check(digest(normal) != digest(fault), "The isolated panic binary must differ from the normal Release")
    root = args.output.resolve()
    root.mkdir(exist_ok=False, parents=True)
    env = {k: v for k, v in os.environ.items() if not k.startswith("NG_")}
    port, config, database = install(normal, validator, root, env=env)
    original_inode = database.stat().st_ino
    receipt = database.with_name(database.name + ".last-exit.json")
    initial = run_host(normal, port, config, root, "original", database, env)
    clean = json.loads(receipt.read_bytes())
    check(initial["exit"] == 0 and clean["outcome"] == "clean", "The original Release did not retire cleanly")

    aborted = run_host(fault, port, config, root, "aborted", database,
                       {**env, "NG_GATEWAY_ISOLATED_ABORT_TRIGGER": str(root / "allow-abort")}, abort=True)
    check(aborted["exit"] == -signal.SIGABRT and
          "controlled Release panic after readiness" in (root / "aborted.stderr").read_text(errors="replace"),
          "The isolated process did not abort at the expected panic site")
    check(json.loads(receipt.read_bytes()) == clean, "The abort produced a synthetic clean exit receipt")

    recovered = run_host(normal, port, config, root, "recovered", database, env)
    after = recovered["readback"]
    check(recovered["exit"] == 0 and len(after) == 2 and aborted["readback"],
          "The restarted Release omitted its current or previous run")
    interrupted_run = aborted["readback"][0][1]
    check(after[0][1] != interrupted_run and after[1][1:] == (interrupted_run, None)
          and database.stat().st_ino == original_inode, "The restart lost the interrupted run or replaced its database")
    final = json.loads(receipt.read_bytes())
    check(final["outcome"] == "clean" and final["run_id"] == after[0][1], "The recovered run did not retire cleanly")
    (root / "terminal.json").write_text(json.dumps({
        "exit_code": 0, "db_inode": original_inode, "original": initial, "aborted": aborted, "recovered": recovered,
        "final_exit": final, "validator_sha256": digest(validator), "config_sha256": digest(config),
    }, indent=2) + "\n")


if __name__ == "__main__":
    main()
