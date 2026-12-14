"""Bind later foundation verification decisions to the unchanged released product."""

from hashlib import file_digest, sha256
import json
from io import BytesIO
import os
from pathlib import Path
import re
import subprocess
import tarfile

from evidence import ROOT, require, unique_object


def ingress_manifest():
    """Decode immutable field names at the archive boundary, never during module import."""
    raw = (Path(__file__).resolve().parent / "archive/ingress.json").read_bytes()
    require(sha256(raw).hexdigest() == "3aff0c30bd3fea1ceeeaa26cdb1954399a79e766095d1c24c9bd4b907474614d",
            "Frozen ingress feature manifest changed")
    data = json.loads(raw, object_pairs_hook=unique_object)
    data["product_revision"] = data.pop("p01_product_revision")
    data["baseline_commit"] = data.pop("p00_commit")
    return data


def reference_feature():
    feature, = ingress_manifest()["cargo_features"]
    require(feature.startswith("ng-gateway-bin/"), "Reference feature belongs to another binary")
    return feature


# Only the original product may authorize a historical replay. Changes to current
# verification code do not qualify it as that product.
LOCAL_CONFIGURATION = "deploy/env/.env"
# Git tree metadata for the comment-only edit reviewed with the December 2 audit.
REVIEWED_CONFIGURATION_CHANGE = (
    b":100644 100644 8e7729f3f15c77ec6aebe288a1b14678d5ae294b "
    b"5b82f9c40abd46a9d31d9e5d1a01c5910f5af9b3 M\0" + os.fsencode(LOCAL_CONFIGURATION) + b"\0"
)


def git(*args, checkout=ROOT):
    """Read immutable revision or worktree metadata without changing Git state."""
    return subprocess.check_output(["git", *args], cwd=checkout, timeout=30)


def paths(output):
    return {os.fsdecode(value) for value in output.split(b"\0") if value}


def verify_input_changes(commit, head, checkout):
    """Validate committed inputs and local source changes without opening the operator's configuration."""
    committed = paths(git("diff", "--no-renames", "--name-only", "-z", commit, head, "--", checkout=checkout))
    if LOCAL_CONFIGURATION in committed:
        change = git("diff-tree", "-r", "--no-renames", "--raw", "--no-abbrev", "-z", commit, head,
                     "--", LOCAL_CONFIGURATION, checkout=checkout)
        if change == REVIEWED_CONFIGURATION_CHANGE:
            committed.remove(LOCAL_CONFIGURATION)
    # Local overrides are excluded from the image. Both committed blobs above remain mandatory.
    product = ("--", ".", f":(top,exclude,literal){LOCAL_CONFIGURATION}")
    working = paths(git("diff", "--no-renames", "--name-only", "-z", commit, *product, checkout=checkout))
    staged = paths(git("diff", "--cached", "--no-renames", "--name-only", "-z", commit, *product,
                       checkout=checkout))
    untracked = paths(git("ls-files", "--others", "--exclude-standard", "-z", *product, checkout=checkout))
    unknown = (committed | working | staged | untracked)
    require(not unknown, f"Inputs outside the approved verification changes differ: {sorted(unknown)}")


def verify_frozen_ancestor(commit):
    """Resolve the original product revision in the delivery repository's history."""
    require(re.fullmatch(r"[a-f0-9]{40}", commit), "Missing approved foundation product revision")
    resolved = git("rev-parse", "--verify", f"{commit}^{{commit}}").decode().strip()
    require(resolved == commit, "The original product commit is missing")
    require(subprocess.run(["git", "merge-base", "--is-ancestor", commit, "HEAD"],
                           cwd=ROOT, timeout=30, check=False).returncode == 0,
            "The checked-out source does not descend from the frozen product")
    return commit


def archived_release_inputs(commit, packages):
    """Read the issued package inputs from the immutable release tree."""
    verify_frozen_ancestor(commit)
    source = git("archive", "--format=tar", commit, "--", *packages)
    inputs = {}
    with tarfile.open(fileobj=BytesIO(source), mode="r:") as archive:
        for member in archive:
            if member.isfile():
                with archive.extractfile(member) as stream:
                    inputs[member.name] = file_digest(stream, "sha256").hexdigest()
    require(all(f"{name}/Cargo.toml" in inputs and f"{name}/src/lib.rs" in inputs for name in packages),
            "The released Git tree omitted a public package")
    ui = git("rev-parse", f"{commit}:ng-gateway-ui").decode().strip()
    return inputs, ui


def verify_frozen_product(commit):
    """Return the original Git revision after comparing its live product inputs."""
    verify_frozen_ancestor(commit)
    head = git("rev-parse", "--verify", "HEAD^{commit}").decode().strip()
    verify_input_changes(commit, head, ROOT)
    ignore = git("show", f"{commit}:.dockerignore").decode().splitlines()
    require(f"/{LOCAL_CONFIGURATION}" in ignore, "The frozen image build did not exclude the local configuration")
    ui = ROOT / "ng-gateway-ui"
    require(Path(os.fsdecode(git("rev-parse", "--show-toplevel", checkout=ui).strip())).resolve() == ui
            and git("rev-parse", "HEAD", checkout=ui) == git("rev-parse", f"{commit}:ng-gateway-ui")
            and not git("status", "--porcelain", "--untracked-files=all", checkout=ui),
            "The current UI differs from the frozen product gitlink")
    return commit
