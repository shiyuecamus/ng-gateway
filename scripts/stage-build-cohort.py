#!/usr/bin/env python3
"""Copy the artifacts of one completed xtask build into a private package payload."""

import argparse
from collections import Counter
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import re
import stat
from tempfile import TemporaryDirectory

from native_target import TARGETS, matches_target

MANIFEST = "ng-plugin-build-manifest.json"
CHECKSUMS = "ng-plugin-build-payload.sha256"
MANIFEST_LIMIT = 64 * 1024
PAYLOAD_COUNTS = Counter({"bin": 1, "drivers": 10, "plugins": 4})
SDK_REFERENCE_COUNTS = Counter({"bin": 1, "drivers": 1, "plugins": 1})


@contextmanager
def open_regular(path):
    descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(descriptor, "rb") as stream:
        if not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
            raise ValueError(f"Not a regular build artifact: {path}")
        yield stream


def is_sha256(value):
    return isinstance(value, str) and re.fullmatch(r"[0-9a-f]{64}", value) is not None


def payload_manifest(source, target, sdk_reference):
    with open_regular(source / MANIFEST) as stream:
        raw = stream.read(MANIFEST_LIMIT + 1)
    if len(raw) > MANIFEST_LIMIT:
        raise ValueError("Build manifest exceeds its size limit")
    manifest = json.loads(raw)
    if not isinstance(manifest, dict) or not is_sha256(manifest.get("build_id")):
        raise ValueError("Invalid SDK build identity")
    artifacts = manifest.get("artifacts")
    suffix = "so" if TARGETS[target][0] == "Linux" else "dylib"
    expected = SDK_REFERENCE_COUNTS if sdk_reference else PAYLOAD_COUNTS
    if not isinstance(artifacts, list) or len(artifacts) != sum(expected.values()):
        raise ValueError("Build manifest artifact count differs from the selected package")
    names = re.compile(rf"libng_(driver|plugin)_[a-z0-9_]+\.{suffix}")
    counts, files = Counter(), {}
    for row in artifacts:
        if not isinstance(row, dict):
            raise ValueError("Invalid build manifest artifact")
        name, digest = row.get("filename"), row.get("sha256")
        if not isinstance(name, str) or name in files or not is_sha256(digest):
            raise ValueError("Invalid or duplicate build manifest artifact")
        if name == "ng-gateway-bin":
            owner = "bin"
            path = Path(owner) / name
        else:
            match = names.fullmatch(name)
            if match is None:
                raise ValueError(f"Unexpected artifact for {target}: {name}")
            owner = "drivers" if match[1] == "driver" else "plugins"
            path = Path(owner) / "builtin" / name
        counts[owner] += 1
        files[name] = (path, digest)
    if counts != expected:
        raise ValueError("Host, driver and plugin counts differ from the selected package")
    if sdk_reference and set(files) != {
        "ng-gateway-bin",
        f"libng_driver_modbus.{suffix}",
        f"libng_plugin_thingsboard.{suffix}",
    }:
        raise ValueError("SDK reference requires the Modbus driver and ThingsBoard plugin")
    return manifest["build_id"], raw, files


def copy_verified(source, destination, target, expected):
    digest = hashlib.sha256()
    with open_regular(source) as incoming:
        header = incoming.read(64)
        if not matches_target(header, target):
            raise ValueError(f"Artifact {source.name} does not match {target}")
        with destination.open("xb") as outgoing:
            outgoing.write(header)
            digest.update(header)
            while chunk := incoming.read(1024 * 1024):
                outgoing.write(chunk)
                digest.update(chunk)
    if digest.hexdigest() != expected:
        raise ValueError(f"Artifact {source.name} differs from the build manifest")
    destination.chmod(0o755)


def stage(source, output, target, *, sdk_reference=False):
    if output.exists() or output.is_symlink():
        raise ValueError(f"Package payload already exists: {output}")
    build_id, manifest, files = payload_manifest(source, target, sdk_reference)
    output.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(prefix=".gateway-cohort-", dir=output.parent) as temporary:
        payload = Path(temporary) / "payload"
        for directory in ("bin", "drivers/builtin", "plugins/builtin", "libexec"):
            (payload / directory).mkdir(parents=True)
        for name, (path, digest) in files.items():
            copy_verified(source / name, payload / path, target, digest)
        receipt = payload / "libexec" / MANIFEST
        receipt.write_bytes(manifest)
        receipt.chmod(0o644)
        checksums = payload / "libexec" / CHECKSUMS
        rows = (f"{digest}  {path.as_posix()}\n" for path, digest in sorted(files.values()))
        checksums.write_text("".join(rows), encoding="ascii")
        checksums.chmod(0o644)
        payload.rename(output)
    print(f"Staged build {build_id} for {target}: {len(files)} artifacts")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--target", required=True, choices=sorted(TARGETS))
    parser.add_argument("--sdk-reference", action="store_true",
                        help="stage the exact host, Modbus and ThingsBoard reference cohort")
    args = parser.parse_args()
    try:
        stage(args.source, args.output, args.target, sdk_reference=args.sdk_reference)
    except (OSError, ValueError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
