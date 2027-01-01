"""Acquire pinned source inputs for both native and container builds."""

import hashlib
import os
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parent
FIXTURES = ROOT / "fixtures"
LOCKS = ROOT / "locks"


def run(args, cwd, *, env=None):
    """Run one build step with bounded parallelism and no shell expansion."""
    return subprocess.run(
        args, cwd=cwd, check=True, timeout=1200,
        env={**os.environ, "CMAKE_BUILD_PARALLEL_LEVEL": "2", "MAKEFLAGS": "-j2", **(env or {})},
    )


def sha256(path):
    with Path(path).open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def verify(path, digest):
    with Path(path).open("rb") as source:
        actual = hashlib.file_digest(source, "sha512" if len(digest) == 128 else "sha256").hexdigest()
    if actual != digest:
        raise ValueError(f"{path}: expected {digest}, got {actual}")


def fetch(url, digest, dest):
    """Publish a download only after verifying its pinned digest."""
    dest = Path(dest)
    with tempfile.NamedTemporaryFile(dir=dest.parent) as tmp:
        run(["curl", "--fail", "--silent", "--show-error", "--location",
             "--proto", "=https", "--proto-redir", "=https", "--retry", "2",
             "--connect-timeout", "20", "--max-time", "360", "-o", tmp.name, url], dest.parent)
        verify(tmp.name, digest)
        os.link(tmp.name, dest)
    return dest


def checkout(url, commit, dest):
    """Fetch a single upstream object without consulting local Git redirects."""
    if not url.startswith("https://") or not re.fullmatch("[0-9a-f]{40}", commit):
        raise ValueError(f"Unpinned upstream: {url} {commit}")
    dest = Path(dest)
    env = {"GIT_TERMINAL_PROMPT": "0", "GIT_ALLOW_PROTOCOL": "https",
           "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull}
    run(["git", "init", "-q", dest], dest.parent, env=env)
    run(["git", "-c", "http.lowSpeedLimit=512", "-c", "http.lowSpeedTime=60",
         "fetch", "--depth=1", "--no-tags", url, commit], dest, env=env)
    run(["git", "checkout", "--quiet", "--detach", commit], dest, env=env)
    return dest
