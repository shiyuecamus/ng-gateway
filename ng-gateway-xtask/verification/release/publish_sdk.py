#!/usr/bin/env python3.13
"""Publish the reviewed SDK archives and OCI graph, or resume an interrupted publication."""

import argparse
import fcntl
from hashlib import sha256
import json
from pathlib import Path
import subprocess
import sys
from tempfile import mkdtemp
from time import monotonic, sleep
from urllib.error import HTTPError

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from evidence import ROOT, digest, require, unique_object
from execution import execute, save
from release.public_release import (INDEX_TYPES, PACKAGES, REPOSITORY, check_consumers, frozen_commit,
                                    indexed_version, public_manifests, public_registry, request)
from release.identity import ABI_MAJOR, VERSION
from release.verify_sdk import staged_manifests, verify_staged_journey


def git(checkout, *arguments):
    return subprocess.check_output(["git", "--no-replace-objects", *arguments], cwd=checkout,
                                   text=True, timeout=120).strip()


def check_remote(checkout, commit):
    """Require an already pushed release, including when main has since advanced."""
    head, branch = git(checkout, "ls-remote", "--exit-code", "origin", "refs/heads/main").split()
    require(branch == "refs/heads/main", "Expected the release remote's main branch")
    if head != commit:
        git(checkout, "fetch", "--no-tags", "origin", "refs/heads/main")
        fetched = git(checkout, "rev-parse", "FETCH_HEAD")
        require(head == fetched, "The remote main changed during verification; retry with a new read")
        git(checkout, "merge-base", "--is-ancestor", commit, fetched)
    return head


def crate_published(name, checksum):
    entry = indexed_version(name, VERSION)
    if entry is None:
        return False
    require(entry["cksum"] == checksum and entry["yanked"] is False,
            f"Existing {name} {VERSION} has another checksum or is yanked")
    return True


def tag_published(tag, index):
    registry, authorization = public_registry()
    try:
        headers, data = request(f"{registry}/manifests/{tag}", {"Authorization": authorization, "Accept": INDEX_TYPES})
    except HTTPError as error:
        if error.code == 404 and any(row["code"] == "MANIFEST_UNKNOWN"
                                     for row in json.loads(error.read(8192)).get("errors", [])):
            return False
        raise
    require(headers.get("Docker-Content-Digest") == index and "sha256:" + sha256(data).hexdigest() == index,
            f"Existing {tag} points to a different OCI index")
    return True


def recorded(out, name, checkout, argv, *, allowed=(0,)):
    directory = out / name
    directory.mkdir()
    terminal = execute([str(arg) for arg in argv], directory, out, 7200, separate_stderr=True, cwd=checkout)
    save(directory / "terminal.json", terminal)
    require(terminal["state"] in ("PASSED", "FAILED") and terminal["exit_code"] in allowed,
            f"{name} failed; see {directory}")


def staged_inputs(args):
    staged = json.loads(args.staged_receipt.read_bytes(), object_pairs_hook=unique_object)
    require((staged["scope"], staged["sdk"], staged["abi"]) == ("local_staging", VERSION, ABI_MAJOR),
            "Expected a qualified local SDK staging receipt")
    commit, ui = staged["commit"], staged["ui_commit"]
    require(frozen_commit(args.checkout) == commit and git(args.checkout, "rev-parse", "HEAD:ng-gateway-ui") == ui,
            "Staging and the clean release checkout must have the same main and UI commits")
    rows = staged["crates"]
    require(tuple(row["name"] for row in rows) == PACKAGES and all(row["version"] == VERSION for row in rows),
            "The staging receipt must contain the four SDK packages in dependency order")
    checksums = {name: digest(args.packages / f"{name}-{VERSION}.crate") for name in PACKAGES}
    require(checksums == {row["name"]: row["sha256"] for row in rows}, "The Cargo archives differ from staging")
    require(digest(args.oci_archive) == staged["local_archive_sha256"], "The OCI archive differs from staging")
    index = staged["image"]["index_digest"]
    children = staged_manifests(args.oci_archive, index, commit, ui_commit=ui)
    require(staged["image"]["repository"] == REPOSITORY and children == staged["image"]["manifests"],
            "The reference repository or Linux child digests differ from staging")
    verify_staged_journey(args.staged_receipt, staged, checksums, children, args.oci_archive)
    check_consumers(staged["consumers"], index, children, commit=commit, version=VERSION, staged=True)
    return staged, checksums, index, children


def publish(args, out):
    staged, checksums, index, children = staged_inputs(args)
    commit, ui = staged["commit"], staged["ui_commit"]
    heads = {"main": check_remote(args.checkout, commit), "ui": check_remote(args.checkout / "ng-gateway-ui", ui)}
    tag = f"sdk-{VERSION}"
    existing = {name: crate_published(name, value) for name, value in checksums.items()}
    published_tag = tag_published(tag, index)
    if args.verify_only:
        require(all(existing.values()) and published_tag,
                "Public verification requires all four archives and the reviewed OCI index")
    elif published_tag:
        public_manifests(index, commit, tag=tag, ui_commit=ui)
    save(out / "inputs.json", {"commit": commit, "gitlink": ui, "remote_heads": heads, "crates": checksums,
                               "index": index, "children": children, "already_published": existing,
                               "staging_sha256": digest(args.staged_receipt), "verify_only": args.verify_only})
    if args.verify_only:
        public_children, *_ = public_manifests(index, commit, tag=tag, ui_commit=ui)
        require(public_children == children, "The published Linux manifests differ from staging")
        save(out / "registry.json", {"index": index, "children": public_children})
        return
    for name, checksum in checksums.items():
        if not crate_published(name, checksum):
            target = out / f"cargo-{name}"
            options = ["--locked", "--registry", "crates-io", "--target-dir", target, "-p", name]
            recorded(out, f"{name}-dry-run", args.checkout, ["cargo", "publish", "--dry-run", *options])
            recorded(out, f"{name}-package", args.checkout, ["cargo", "package", *options])
            require(digest(target / "package" / f"{name}-{VERSION}.crate") == checksum,
                    f"Individual {name} package differs from its qualified archive")
            require(frozen_commit(args.checkout) == commit, "The checkout changed during Cargo verification")
            if not crate_published(name, checksum):
                recorded(out, f"{name}-publish", args.checkout, ["cargo", "publish", *options], allowed=(0, 101))
            deadline = monotonic() + 120
            while not crate_published(name, checksum):
                require(monotonic() < deadline, f"Public {name} {VERSION} is still unavailable; inspect {out}")
                sleep(4)
        save(out / f"{name}-registry.json", {"version": VERSION, "checksum": checksum, "non_yanked": True})
    if not tag_published(tag, index):
        require(frozen_commit(args.checkout) == commit and digest(args.oci_archive) == staged["local_archive_sha256"],
                "The frozen checkout or the staged OCI changed during Cargo publication")
        recorded(out, "oras-copy", args.checkout, [args.oras, "cp", "--from-oci-layout",
                                                  f"{args.oci_archive}@{index}", f"docker.io/{REPOSITORY}:{tag}"])
    public_children, *_ = public_manifests(index, commit, tag=tag, ui_commit=ui)
    require(public_children == children, "The published Linux manifests differ from staging")
    save(out / "registry.json", {"index": index, "children": public_children})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--checkout", type=Path, default=ROOT, help="Clean checkout of the frozen release")
    for option in ("staged-receipt", "packages", "oci-archive", "output"):
        parser.add_argument(f"--{option}", type=Path, required=True)
    parser.add_argument("--oras", default="oras", help="ORAS executable used for digest-preserving OCI transfer")
    parser.add_argument("--verify-only", action="store_true", help="Verify public artifacts without publishing anything")
    args = parser.parse_args()
    args.checkout = args.checkout.resolve(strict=True)
    args.oci_archive = args.oci_archive.resolve(strict=True)
    args.output = args.output.resolve()
    args.output.mkdir(parents=True, exist_ok=True)
    common = Path(git(args.checkout, "rev-parse", "--path-format=absolute", "--git-common-dir"))
    with (common / "ng-gateway-sdk-publish.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        out = Path(mkdtemp(prefix=f"sdk-{VERSION}-publish-", dir=args.output))
        print(f"Publication receipts: {out}", flush=True)
        publish(args, out)
    print(f"Verified public SDK {VERSION} and both OCI manifests.")


if __name__ == "__main__":
    main()
