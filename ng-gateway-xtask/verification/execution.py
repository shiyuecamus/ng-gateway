"""Run one foundation verifier in an owned process group."""

from contextlib import contextmanager, nullcontext
from datetime import UTC, datetime
import fcntl
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
from tempfile import NamedTemporaryFile, TemporaryDirectory
import time

from evidence import ROOT, digest, evaluate, require, unique_object

RECEIPT_ENV = "NG_GATEWAY_BUILD_RECEIPT"
WORKER_ROOT_ENV = "NG_GATEWAY_CURRENT_WORKER_ROOT"
CONTRACT_RULES_ENV = "NG_GATEWAY_CONTRACT_RULE_EVIDENCE"
POLL_SECONDS = 0.25
DISK_SAMPLE_SECONDS = 2
MAXIMUM_LOG_BYTES = 64 * 1024 * 1024


def run_recorded(argv, log, *, cwd=ROOT, timeout=120, environment=None):
    """Keep raw child output even when its command fails or times out."""
    stdout, stderr = log.with_suffix(".stdout"), log.with_suffix(".stderr")
    with stdout.open("xb") as out, stderr.open("xb") as err:
        child = subprocess.run(argv, cwd=cwd, stdout=out, stderr=err, check=False, timeout=timeout, env=environment)
    require(all(path.stat().st_size <= MAXIMUM_LOG_BYTES for path in (stdout, stderr)),
            f"Verifier output exceeded its read limit: {log.name}")
    return child.returncode, stdout


def hosted_temp():
    """Resolve the GitHub-hosted job directory when the runner supplies it."""
    if (os.environ.get("GITHUB_ACTIONS") == "true"
            and os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted"):
        return Path(os.environ["RUNNER_TEMP"]).resolve(strict=True)
    return None


def on_verifier_volume(path, target):
    """Accept the hosted job volume and its checkout's standard Cargo target."""
    temporary = hosted_temp()
    return (temporary is None or temporary in path.parents
            or target == ROOT / "target" and path.is_relative_to(target))


def save(path, data):
    """Publish exactly one record at an unused path."""
    with path.open("x") as stream:
        json.dump(data, stream, ensure_ascii=False, indent=2)
        stream.write("\n")


@contextmanager
def interruption_request():
    """Defer a signal until the worker and all of its descendants are reaped."""
    pending = None

    def remember(number, _frame):
        nonlocal pending
        if pending is None:
            pending = number

    before = {sig: signal.signal(sig, remember) for sig in (signal.SIGINT, signal.SIGTERM)}
    try:
        yield lambda: pending
    finally:
        for sig, handler in before.items():
            signal.signal(sig, handler)


def leader_exited(worker):
    """Keep the child waitable so its process group cannot be confused with a reused PID."""
    return os.waitid(os.P_PID, worker.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT) is not None


def live_descendants(worker):
    """Return live processes in this verifier's owned group."""
    rows = subprocess.check_output(["/bin/ps", "-ax", "-o", "pid=", "-o", "pgid=", "-o", "stat="],
                                   text=True, timeout=5)
    return [int(pid) for pid, group, status in (row.split() for row in rows.splitlines() if row.strip())
            if int(group) == worker.pid and int(pid) != worker.pid and not status.startswith("Z")]


def retire(worker):
    """Stop this verifier's group and wait for its terminal result."""
    for notification, delay in ((signal.SIGTERM, 10), (signal.SIGKILL, 5)):
        if leader_exited(worker) and not live_descendants(worker):
            return worker.wait()
        try:
            os.killpg(worker.pid, notification)
        except ProcessLookupError:
            pass
        deadline = time.monotonic() + delay
        while time.monotonic() < deadline:
            if leader_exited(worker) and not live_descendants(worker):
                return worker.wait()
            time.sleep(POLL_SECONDS)
    raise TimeoutError("foundation verifier did not retire its process group")


def observe_free_bytes(target):
    """Read optional storage telemetry for the terminal receipt."""
    try:
        return shutil.disk_usage(target).free
    except OSError:
        return None


def ordered_measurement_end(terminal, previous_end):
    """Check adjacent measured runs in their recorded clock domain."""
    previous = previous_end.isoformat() if isinstance(previous_end, datetime) else previous_end
    end = evaluate("measurement_end", terminal=terminal, previous=previous)
    return datetime.fromisoformat(end) if isinstance(end, str) else end


def execute(command, directory, target, timeout, *, separate_stderr=False, log_name="command.log",
            environment=None, cwd=ROOT, progress=None):
    """Retain the actual terminal state and raw output under one run directory."""
    start_ns = time.monotonic_ns()
    start = start_ns / 1_000_000_000
    started = datetime.now(UTC).isoformat()
    initial_free = minimum = observe_free_bytes(target)
    exit_code = reason = external = error = cleanup = None
    leaked = []
    log = directory / log_name
    diagnostic = log.with_suffix(".stderr")
    stderr = diagnostic.open("xb") if separate_stderr else nullcontext(subprocess.STDOUT)
    with (stderr as errors, interruption_request() as interrupted, log.open("xb") as output,
          (log.open("rb") if progress is not None else nullcontext()) as reader):
        worker = None
        try:
            if interrupted() is None:
                worker = subprocess.Popen(command, cwd=cwd, stdout=output, stderr=errors,
                                          env={**(os.environ if environment is None else environment),
                                               "CARGO_TARGET_DIR": str(target)},
                                          start_new_session=True)
                sample_at = start
                while True:
                    external = interrupted()
                    if external is not None:
                        break
                    now = time.monotonic()
                    finished = leader_exited(worker)
                    # Mirror live progress without redirecting child output through a pipe.
                    if reader is not None:
                        chunk = reader.read(64 * 1024)
                        if chunk:
                            progress.write(chunk)
                            progress.flush()
                    if finished or now >= sample_at:
                        free = observe_free_bytes(target)
                        if free is not None:
                            minimum = free if minimum is None else min(minimum, free)
                        sample_at = now + DISK_SAMPLE_SECONDS
                    if finished:
                        leaked = live_descendants(worker)
                        if leaked:
                            error = "foundation verifier exited with live descendants"
                        break
                    if now - start > timeout:
                        reason = "ENVIRONMENT_DECLARED_OPERATION_TIMEOUT"
                        break
                    time.sleep(POLL_SECONDS)
            else:
                external = interrupted()
        except (OSError, subprocess.SubprocessError) as failure:
            error = str(failure)
        finally:
            if worker is not None:
                try:
                    exit_code = retire(worker)
                except (OSError, subprocess.SubprocessError) as failure:
                    cleanup = str(failure)
    end_ns = time.monotonic_ns()
    state = evaluate("terminal", exit_code=exit_code, runner_error=error, cleanup_error=cleanup,
                     environment_stop=reason, external_signal=external,
                     unretired_group_members_after_leader_exit=leaked)
    result = {
        "state": state, "at_utc": started, "argv": command, "cwd": str(cwd), "target": str(target),
        "exit_code": exit_code, "environment_stop": reason, "external_signal": external,
        "runner_error": error, "cleanup_error": cleanup, "unretired_group_members_after_leader_exit": leaked,
        "free_bytes_at_start": initial_free, "minimum_free_bytes": minimum,
        "monotonic_ns": {"start": start_ns, "end": end_ns},
        "elapsed_seconds": (end_ns - start_ns) / 1_000_000_000,
        "log": {"path": str(log), "sha256": digest(log)},
    }
    if separate_stderr:
        result["stderr"] = {"path": str(diagnostic), "sha256": digest(diagnostic)}
    return result


def run_verifier(script, name, *, timeout, worker_args=()):
    """Retire direct-run output after reporting it, or lend it to the current summary run."""
    hosted = hosted_temp()
    target = Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target").resolve()
    if hosted is not None:
        require(on_verifier_volume(target, target) and target.is_dir(),
                "Hosted verification requires its job-local Cargo target")
    else:
        target.mkdir(parents=True, exist_ok=True)
    for profile in ("debug", "release"):
        for lock_name in (".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"):
            lock = target / profile / lock_name
            if lock.is_file():
                with lock.open("r+b") as stream:
                    fcntl.flock(stream.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)

    require(re.fullmatch(r"[a-z][a-z0-9-]*", name), "Invalid verifier name")
    capture = os.environ.get(WORKER_ROOT_ENV)
    if capture:
        parent = Path(capture)
        require(parent.is_absolute() and target in parent.parents and parent.resolve() == parent,
                "Current verification output escaped the build target")
        directory = parent / name
        directory.mkdir(parents=True)
        storage = nullcontext(directory)
    else:
        storage = TemporaryDirectory(prefix=f"foundation-{name}-", dir=target)
    with storage as directory:
        directory = Path(directory)
        command = [sys.executable, "-B", str(script), *worker_args, "--worker", str(directory)]
        result = execute(command, directory, target, timeout)
        if capture:
            save(directory / "terminal.json", result)
            print(json.dumps(result, ensure_ascii=False))
        else:
            print_verifier_outcome(directory, result, name)
    if result["state"] == "INTERRUPTED":
        return 128 + result["external_signal"], directory if capture else None
    return (0 if result["state"] == "PASSED" else 1), directory if capture else None


def print_verifier_outcome(directory, result, name):
    """Print the actionable gate outcome before deleting its scratch files."""
    summary = {key: result[key] for key in ("state", "exit_code", "environment_stop", "external_signal",
                                             "runner_error", "cleanup_error", "unretired_group_members_after_leader_exit")}
    report = {}
    path = directory / "report.json"
    if path.is_file() and path.stat().st_size <= MAXIMUM_LOG_BYTES:
        report = json.loads(path.read_bytes(), object_pairs_hook=unique_object)
        summary.update({key: report[key] for key in ("suite", "scope", "coverage", "passed", "remaining",
                        "missing_source_scenarios", "invariants_outside_registry", "native_abi_layout",
                        "native_abi_remaining", "publication_remaining", "retired_paths_remaining") if key in report})
        if "external" in report:
            summary.update(checkout=report["checkout"], component_passed=report["component_passed"],
                           external=report["external"], cargo_events_sha256=report["cargo_events_sha256"],
                           cargo_lock_sha256=report["build"]["cargo_lock_sha256"], toolchain=report["build"]["toolchain"])
        if "cases" in report:
            summary["failed_cases"] = {case["id"]: case["state"] for case in report["cases"]
                                       if case["state"] != "PASSED"}
    if result["state"] != "PASSED":
        with Path(result["log"]["path"]).open("rb") as stream:
            stream.seek(max(0, stream.seek(0, os.SEEK_END) - 4096))
            lines = stream.read().decode(errors="replace").strip().splitlines()
        if lines:
            summary["diagnostic"] = lines[-1].replace(str(directory) + "/", "")
    if name in {"collection-system", "delivery-system", "lifecycle-system"}:
        suite = name.removesuffix("-system")
        if "external" not in summary:
            summary.update(suite=suite, checkout=evaluate("checkout"), coverage="incomplete",
                           cargo_lock_sha256=digest(ROOT / "Cargo.lock"), terminal_log_sha256=result["log"]["sha256"],
                           remaining=[summary.get("diagnostic") or result["runner_error"] or result["state"]])
        require(summary["suite"] == suite, "Worker produced another suite's summary")
        destination = ROOT / "ng-gateway-xtask/verification/results" / (suite.lower() + "-system")
        tests = {case["id"]: {key: case[key] for key in ("name", "source", "package", "target", "state", "artifact_sha256")}
                 for case in report.get("cases", [])}
        command = ["cargo", "xtask", "verify", "system", "--suite", suite]
        if suite == "lifecycle" and "--systemd-machine" in result["argv"]:
            index = result["argv"].index("--systemd-machine")
            command.extend(result["argv"][index:index + 2])
        retain_summary(destination, {**summary, "component_cases": tests,
            "command": command,
            "worker_argv": result["argv"], "started_at": result["at_utc"],
            "elapsed_seconds": result["elapsed_seconds"]}, stem="results")
    print(json.dumps(summary, ensure_ascii=False))


def retain_summary(directory, report, *, stem="summary"):
    """Atomically publish at most the current and previous bounded result."""
    data = (json.dumps(report, indent=2) + "\n").encode()
    require(len(data) <= 20 * 1024 * 1024, "Verification summary includes oversized raw evidence")
    directory.mkdir(parents=True, exist_ok=True)
    fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX)
        current, previous = (directory / name for name in (f"current-{stem}.json", f"previous-{stem}.json"))
        with NamedTemporaryFile(dir=directory, delete=False) as output:
            staging = Path(output.name)
            try:
                output.write(data)
                output.flush()
                os.fsync(output.fileno())
                if current.is_file():
                    with NamedTemporaryFile(dir=directory, delete=False) as backup:
                        backup_path = Path(backup.name)
                        try:
                            backup.write(current.read_bytes())
                            backup.flush()
                            os.replace(backup_path, previous)
                        finally:
                            backup_path.unlink(missing_ok=True)
                os.replace(staging, current)
            finally:
                staging.unlink(missing_ok=True)
    finally:
        os.close(fd)
    return current
