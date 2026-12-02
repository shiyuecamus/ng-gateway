"""Bind later Phase-01 verification decisions to the unchanged released product."""

import os
from pathlib import Path
import re
import subprocess

from check import ROOT, require

POLICY = "ng-gateway-xtask/policy/phase-01/"
VERIFICATION_CHANGES = {
    ".github/workflows/check-build.yml",
    ".github/workflows/docs-pages.yml",
    ".gitignore",
    "CNAME",
    "docs/architecture-refactor/phases/phase-01-engineering-foundation.md",
    "ng-gateway-xtask/tests/command_receipt.py",
    *(POLICY + name for name in (
        "check.py", "command_receipt.py", "current_results.py", "exit-criteria.md", "frozen_product.py",
        "ledger.json", "performance-workloads.json", "platform-and-release-scope.md", "public_release.py",
        "system_verify.py", "performance_run.py", "performance/observe_dirty.py",
        "performance/observe_zero_rules.py", "performance/frozen_observations.py",
    )),
}
LOCAL_CONFIGURATION = "deploy/env/.env"


def git(*args, checkout=ROOT):
    """Read immutable revision or worktree metadata without changing Git state."""
    return subprocess.check_output(["git", *args], cwd=checkout, timeout=30)


def paths(output):
    return {os.fsdecode(value) for value in output.split(b"\0") if value}


def verify_frozen_product(commit):
    """Return the original Git revision after comparing its live product inputs."""
    require(re.fullmatch(r"[a-f0-9]{40}", commit), "Missing approved Phase-01 product revision")
    resolved = git("rev-parse", "--verify", f"{commit}^{{commit}}").decode().strip()
    require(resolved == commit, "The original product commit is missing")
    require(subprocess.run(["git", "merge-base", "--is-ancestor", commit, "HEAD"],
                           cwd=ROOT, timeout=30, check=False).returncode == 0,
            "The checked-out source does not descend from the frozen product")
    committed = paths(git("diff", "--no-renames", "--name-only", "-z", commit, "HEAD", "--"))
    working = paths(git("diff", "--no-renames", "--name-only", "-z", commit, "--"))
    working |= paths(git("ls-files", "--others", "--exclude-standard", "-z"))
    unknown = (committed - VERIFICATION_CHANGES) | (working - VERIFICATION_CHANGES - {LOCAL_CONFIGURATION})
    require(not unknown, f"Inputs outside the approved verification changes differ: {sorted(unknown)}")
    ignore = git("show", f"{commit}:.dockerignore").decode().splitlines()
    require(f"/{LOCAL_CONFIGURATION}" in ignore, "The frozen image build did not exclude the local configuration")
    ui = ROOT / "ng-gateway-ui"
    require(Path(os.fsdecode(git("rev-parse", "--show-toplevel", checkout=ui).strip())).resolve() == ui
            and git("rev-parse", "HEAD", checkout=ui) == git("rev-parse", f"{commit}:ng-gateway-ui")
            and not git("status", "--porcelain", "--untracked-files=all", checkout=ui),
            "The current UI differs from the frozen product gitlink")
    return commit
