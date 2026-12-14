"""File exchange with the Rust verifier. No command can be qualified by this module."""

import hashlib
import re
import json
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryFile

DIRECTORY = Path(__file__).resolve().parent
ROOT = DIRECTORY.parents[1]
MAX_PAYLOAD = 64 * 1024 * 1024


def unique_object(pairs):
    obj = {}
    for key, value in pairs:
        if key in obj:
            raise ValueError(f"Duplicate input field: {key}")
        obj[key] = value
    return obj


def evaluate(operation, **facts):
    """Single process boundary for bounded selectors and machine observations."""
    tool = os.environ.get("NG_GATEWAY_VERIFIER")
    command = [tool] if tool else ["cargo", "xtask"]
    message = json.dumps({"operation": operation, "payload": facts}, allow_nan=False, separators=(",", ":")).encode()
    if len(message) > MAX_PAYLOAD:
        raise ValueError(f"Oversized {operation} input")
    with TemporaryFile() as output:
        status = subprocess.run([*command, "verify", "evaluate"], input=message,
                                stdout=output, stderr=subprocess.PIPE, check=False, timeout=300, cwd=ROOT)
        if status.returncode:
            diagnostic = status.stderr.decode(errors="replace").strip()
            raise ValueError(diagnostic[-4096:] or f"Rust verifier exited {status.returncode} for {operation}")
        if output.tell() > MAX_PAYLOAD:
            raise ValueError(f"Oversized {operation} result")
        output.seek(0)
        return json.load(output, object_pairs_hook=unique_object)


SHA256 = re.compile(r"[0-9a-f]{64}")
RUST_INPUTS_COMMAND = (
    "git", "ls-files", "--cached", "--others", "--exclude-standard", "-z", "--",
    "*.rs", "*Cargo.toml", "*Cargo.lock", ".cargo/config", ".cargo/config.toml",
    "rust-toolchain.toml", ".gitattributes", "ng-gateway-protocols/iec61850/assets",
)


def require(condition, reason):
    """Fail closed with an actionable message."""
    if not condition:
        raise ValueError(reason)


def exact_keys(actual, expected, identity):
    """Detect deleted, duplicated, or unexpectedly substituted obligations."""
    actual = list(actual)
    require(len(actual) == len(set(actual)), f"Duplicate {identity}")
    changed = set(actual) ^ expected
    require(not changed, f"{identity} differs from the required keys: {sorted(changed)}")


def digest(path):
    """Compute an exact input digest."""
    sha = hashlib.sha256()
    with path.open("rb") as contents:
        for block in iter(lambda: contents.read(128 * 1024), b""):
            sha.update(block)
    return sha.hexdigest()


def rust_input_names(output):
    """Decode the exact Git manifest used by the executable verification commands."""
    names = output.split(b"\0")
    require(names[-1] == b"" and len(names) > 1, "Git source inventory is missing or incomplete")
    return {name.decode("utf-8") for name in names[:-1]}
