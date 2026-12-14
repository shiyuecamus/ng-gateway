#!/usr/bin/env python3.13
"""Consume a frozen SDK release on both Linux architectures."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from build_receipt import PROTOCOL_TESTS, source_identity, workspace_inputs
from evidence import ROOT, digest, require, unique_object
from release.public_release import (DIGEST, PACKAGES, REPOSITORY, REVISION_LABEL, UI_GITLINK_LABEL, VERSION_LABEL, check_consumers,
                                    check_public_crates, frozen_commit, public_manifests)
from release.identity import ABI_HEADER, ABI_MAJOR, VERSION

sys.path.append(str(PROTOCOL_TESTS))
from public_sdk_journey import exercise, package_checksums, qualified_consumers
from sdk_reference_oci import descriptor


def staged_manifests(archive, index, commit, *, ui_commit=None):
    """Bind the actual local OCI members and image labels before running them."""
    with tarfile.open(archive) as source:
        raw = descriptor(source, index)
        linux = [(row["platform"]["architecture"], row["digest"]) for row in raw["manifests"]
                 if row.get("platform", {}).get("os") == "linux"]
        require(len(linux) == 2 and {arch for arch, _ in linux} == {"amd64", "arm64"},
                "The staged OCI index needs both of the approved Linux architectures")
        for arch, checksum in linux:
            manifest = descriptor(source, checksum)
            config = descriptor(source, manifest["config"]["digest"])
            require(config.get("architecture") == arch and config.get("os") == "linux"
                    and config["config"]["Labels"][REVISION_LABEL] == commit,
                    f"The staged linux/{arch} image differs from the frozen release")
            require(config["config"]["Labels"].get(VERSION_LABEL) == VERSION,
                    f"The staged linux/{arch} SDK image has the wrong version")
            if ui_commit is not None:
                require(config["config"]["Labels"].get(UI_GITLINK_LABEL) == ui_commit,
                        f"The staged linux/{arch} SDK image differs from its UI gitlink")
    return {f"linux/{arch}": value for arch, value in linux}


def verify_staged_journey(path, receipt, checksums, children, archive):
    """Recompute the case digests and inspect both platform outcomes at the publication boundary."""
    proof = receipt["journey_evidence"]
    location = path.parent / "journey-results.json"
    require(proof.get("file") == location.name and not location.is_symlink() and location.is_file()
            and 0 < location.stat().st_size <= 20 * 1024 * 1024 and digest(location) == proof["sha256"],
            "Missing or altered SDK journey evidence")
    data = json.loads(location.read_bytes(), object_pairs_hook=unique_object)
    index = receipt["image"]["index_digest"]
    require(data["version"] == VERSION and data["commit"] == receipt["commit"]
            and data["index"] == index and data["children"] == children and data["crates"] == checksums,
            "SDK journey evidence belongs to another release")
    with tarfile.open(archive) as source:
        images = {platform: descriptor(source, digest_)["config"]["digest"]
                  for platform, digest_ in children.items()}
    require(all(images.get(row["platform"]) == row["image_config"] for row in data["runs"]),
            "The exercised host differs from the staged image configuration")
    consumers = qualified_consumers(data["builds"], data["runs"], index, children, staged=True)
    require(consumers == receipt["consumers"] == data["consumers"], "SDK case digests differ from the actual journey")
    require(digest(location) == proof["sha256"], "SDK journey changed while being checked")


def verify(args):
    """Read registries anonymously, then build and exercise independently pinned consumers."""
    require(__debug__, "SDK verification requires enabled assertions")
    require(DIGEST.fullmatch(args.index), "Expected a full immutable SHA-256 OCI index")
    require(DIGEST.fullmatch(args.arm64) and DIGEST.fullmatch(args.amd64),
            "Both approved Linux child manifest digests are required")
    commit = frozen_commit()
    require(commit == args.commit, "The checkout differs from the approved public commit")
    ui = subprocess.check_output(["git", "rev-parse", "HEAD:ng-gateway-ui"], cwd=ROOT, text=True).strip()
    require(ui == args.ui_commit, "The checked-in gitlink differs from the approved UI commit")
    directory = args.output.resolve()
    directory.mkdir(exist_ok=False, parents=True)
    inputs = {Path(__file__).resolve(), ROOT / "ng-gateway-sdk" / ABI_HEADER, ROOT / "ng-gateway-sdk/boot-contract",
              ROOT / "deploy/docker/gateway.Dockerfile", ROOT / "rust-toolchain.toml",
              PROTOCOL_TESTS / "public_sdk_journey.py", PROTOCOL_TESTS / "sdk_reference_oci.py",
              PROTOCOL_TESTS / "fixtures/peers/budget_host.c"}
    sources = workspace_inputs(directory / "initial-source", inputs)
    sums = package_checksums(args.packages.resolve(strict=True), commit, sources, version=VERSION, header=ABI_HEADER)
    approved = dict(pair.partition("=")[::2] for pair in args.crate)
    require(len(args.crate) == len(PACKAGES) and sums == approved, "The four archives differ from the approved checksums")
    crates = [{"name": name, "version": VERSION, "sha256": sums[name]} for name in PACKAGES]
    local = args.local_archive.resolve(strict=True) if args.local_archive else None
    archive_sha = digest(local) if local else None
    if local:
        children = staged_manifests(local, args.index, commit, ui_commit=ui)
        manifests, url, authorization = None, None, None
    else:
        check_public_crates(crates, version=VERSION)
        children, manifests, url, authorization = public_manifests(args.index, commit, tag=f"sdk-{VERSION}", ui_commit=ui)
    require(children == {"linux/amd64": args.amd64, "linux/arm64": args.arm64},
            "The OCI child manifests differ from the selected release")
    peer = args.modbus_peer.resolve(strict=True)
    require(peer.is_file() and os.access(peer, os.X_OK), "Independent native Modbus peer is unavailable")
    peer_sha = digest(peer)
    scope = "local_staging" if local else "public_consumption"
    raw_result = directory / "journey-results.json"
    with (directory / "consumer-inputs.json").open("x") as output:
        json.dump({"commit": commit, "ui_commit": ui, "crates": crates, "index": args.index, "scope": scope,
                   "children": children, "modbus_peer_sha256": peer_sha,
                   "local_archive_sha256": archive_sha},
                  output, sort_keys=True, indent=2)
        output.write("\n")
    consumers = exercise(peer, sums, args.index, children, manifests, url, authorization,
                         release_commit=commit, version=VERSION, results=raw_result,
                         local_archive=local, staged_packages=args.packages.resolve(strict=True) if local else None)
    check_consumers(consumers, args.index, children, commit=commit, version=VERSION, staged=local is not None)
    require(frozen_commit() == commit and workspace_inputs(directory / "final-source", inputs) == sources
            and peer_sha == digest(peer)
            and (local is None or digest(local) == archive_sha)
            and package_checksums(args.packages, commit, sources, version=VERSION, header=ABI_HEADER) == sums,
            "Public qualification inputs changed while the consumers were running")
    return {"sdk": VERSION, "abi": ABI_MAJOR, "commit": commit, "ui_commit": ui, "scope": scope,
            "source_sha256": source_identity(sources), "local_archive_sha256": archive_sha,
            "crates": crates, "image": {"repository": REPOSITORY, "index_digest": args.index, "manifests": children},
            "modbus_peer_sha256": peer_sha, "consumers": consumers,
            "journey_evidence": {"file": raw_result.name, "sha256": digest(raw_result)}}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("commit", "ui-commit", "index", "amd64", "arm64"):
        parser.add_argument(f"--{name}", required=True)
    parser.add_argument("--crate", action="append", required=True, metavar="NAME=SHA256")
    for name in ("packages", "modbus-peer", "output"):
        parser.add_argument(f"--{name}", type=Path, required=True)
    parser.add_argument("--local-archive", type=Path, help="Verify the staged OCI archive and isolated Cargo registry")
    args = parser.parse_args()
    report = verify(args)
    path = args.output / ("staged-consumption.json" if args.local_archive else "public-consumption.json")
    with path.open("x") as output:
        json.dump(report, output, sort_keys=True, indent=2)
        output.write("\n")
    print(f"Verified SDK {VERSION} on both Linux architectures. Receipt at {path}")


if __name__ == "__main__":
    main()
