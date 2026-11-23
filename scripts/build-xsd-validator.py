#!/usr/bin/env python3
"""Build the pinned, self-contained XSD backend for one explicit gateway target."""

import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import stat
import subprocess
import tarfile
import tempfile
import urllib.request

from native_target import TARGETS, matches_target

VERSION = "2.15.4"
SOURCE_SHA256 = "98087fd181d9070724f3fbc65c7377db03038eb92bd882374daff44940138821"
SOURCE_URL = f"https://download.gnome.org/sources/libxml2/2.15/libxml2-{VERSION}.tar.xz"
ARCHIVE_NAME = f"libxml2-{VERSION}.tar.xz"
CHECKSUMS = "xsd-validator-payload.sha256"
OUTPUT_FILES = ("xmllint", "libxml2-Copyright", CHECKSUMS, "xsd-validator-manifest.json")


def digest(path):
    """Hash the actual source/artifact bytes without using shell commands."""
    value = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(65536), b""):
            value.update(chunk)
    return value.hexdigest()


def run(command):
    """Every compiler step must return a terminal successful exit."""
    subprocess.run(command, check=True)


def snapshot_archive(stream, destination):
    """Validate the same bounded bytes later consumed by tar."""
    identity = hashlib.sha256()
    size = 0
    with destination.open("xb") as archive:
        while chunk := stream.read(65536):
            size += len(chunk)
            if size > 8 * 1024 * 1024:
                raise RuntimeError("source archive exceeds its fixed admission limit")
            identity.update(chunk)
            archive.write(chunk)
    if identity.hexdigest() != SOURCE_SHA256:
        raise RuntimeError("XSD backend source digest mismatch")


def source_snapshot(requested, cache, destination):
    source = requested if requested is not None else cache / ARCHIVE_NAME
    try:
        descriptor = os.open(source, os.O_RDONLY | os.O_NONBLOCK)
    except FileNotFoundError:
        if requested is not None:
            raise
        with urllib.request.urlopen(SOURCE_URL, timeout=30) as response:
            snapshot_archive(response, destination)
        cache.mkdir(parents=True, exist_ok=True)
        with tempfile.NamedTemporaryFile(dir=cache) as cached:
            with destination.open("rb") as archive:
                shutil.copyfileobj(archive, cached)
            cached.flush()
            os.fsync(cached.fileno())
            try:
                os.link(cached.name, source)
            except FileExistsError:
                # A concurrent download has already populated this immutable cache name.
                pass
    else:
        with os.fdopen(descriptor, "rb") as archive:
            if not stat.S_ISREG(os.fstat(archive.fileno()).st_mode):
                raise RuntimeError("XSD backend source archive must be a regular file")
            snapshot_archive(archive, destination)


def publish(prepared, output, previous):
    """Serialize replacements and put the manifest last. Restore prior files on I/O failure."""
    descriptor = os.open(output, os.O_RDONLY | os.O_DIRECTORY)
    try:
        fcntl.flock(descriptor, fcntl.LOCK_EX)
        previous.mkdir()
        for name in OUTPUT_FILES:
            target = output / name
            if target.is_symlink() or (target.exists() and not target.is_file()):
                raise RuntimeError(f"XSD output is not a regular file: {target}")
            if target.exists():
                os.link(target, previous / name)
        installed = []
        try:
            for name in OUTPUT_FILES:
                (prepared / name).replace(output / name)
                installed.append(name)
        except OSError:
            for name in reversed(installed):
                before, target = previous / name, output / name
                if before.exists():
                    before.replace(target)
                else:
                    target.unlink()
            raise
    finally:
        os.close(descriptor)


def main():
    """Stage an explicit-target binary, retained license and complete build provenance."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True, choices=sorted(TARGETS))
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--source-archive", type=Path)
    parser.add_argument("--cache-dir", type=Path, help="Shared cache for the pinned upstream archive")
    parser.add_argument("--cmake-toolchain", type=Path)
    parser.add_argument("--jobs", type=int, default=2)
    args = parser.parse_args()
    if not 1 <= args.jobs <= 16:
        parser.error("--jobs must be in 1..=16")
    native = (platform.system(), platform.machine()) == TARGETS[args.target]
    if not native and args.cmake_toolchain is None:
        parser.error("cross-target XSD builds require an explicit --cmake-toolchain; host binaries are never substituted")
    if args.cmake_toolchain is not None and not args.cmake_toolchain.is_file():
        parser.error("--cmake-toolchain must be an existing file")
    if args.source_archive is not None and not args.source_archive.exists():
        parser.error("explicit source archive does not exist")
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    cache = (args.cache_dir or (output / "build")).resolve()
    toolchain = args.cmake_toolchain.resolve() if args.cmake_toolchain else None
    toolchain_sha256 = digest(toolchain) if toolchain is not None else None
    with tempfile.TemporaryDirectory(prefix=".xsd-validator-", dir=output) as directory:
        fresh = Path(directory)
        archive = fresh / ARCHIVE_NAME
        source_snapshot(args.source_archive, cache, archive)
        source = fresh / f"libxml2-{VERSION}"
        with tarfile.open(archive) as package:
            members = package.getmembers()
            if len(members) > 16000 or sum(item.size for item in members) > 256 * 1024 * 1024:
                raise RuntimeError("XSD backend source extraction exceeds its fixed limits")
            for item in members:
                name = Path(item.name)
                if name.is_absolute() or ".." in name.parts or item.issym() or item.islnk() or not (item.isdir() or item.isfile()):
                    raise RuntimeError("XSD backend archive contains an unsupported entry")
            package.extractall(fresh)
        build = fresh / "cmake"
        options = [
            "-DCMAKE_BUILD_TYPE=Release", "-DBUILD_SHARED_LIBS=OFF",
            "-DLIBXML2_WITH_TESTS=OFF", "-DLIBXML2_WITH_PYTHON=OFF",
            "-DLIBXML2_WITH_ICONV=OFF", "-DLIBXML2_WITH_MODULES=OFF",
        ]
        if toolchain is not None:
            options.append(f"-DCMAKE_TOOLCHAIN_FILE={toolchain}")
        run(["cmake", "-S", str(source), "-B", str(build), *options])
        run(["cmake", "--build", str(build), "--target", "xmllint", "-j", str(args.jobs)])
        binary = build / "xmllint"
        with binary.open("rb") as stream:
            if not matches_target(stream.read(64), args.target):
                raise RuntimeError("built XSD validator header does not match its explicit target")
        version = None
        if native:
            result = subprocess.run([str(binary), "--version"], check=True, capture_output=True, text=True)
            version = result.stdout + result.stderr
            if "libxml version 21504" not in version:
                raise RuntimeError("built backend does not identify the pinned libxml version")
        if toolchain is not None and digest(toolchain) != toolchain_sha256:
            raise RuntimeError("CMake toolchain changed during the XSD build")
        prepared = fresh / "payload"
        prepared.mkdir()
        staged = prepared / "xmllint"
        shutil.copy2(binary, staged)
        staged.chmod(0o755)
        license_file = prepared / "libxml2-Copyright"
        shutil.copy2(source / "Copyright", license_file)
        manifest = {
            "version": VERSION, "target": args.target, "source_url": SOURCE_URL,
            "source_sha256": SOURCE_SHA256, "binary_sha256": digest(staged),
            "license_sha256": digest(license_file),
            "cmake_options": options,
            "toolchain_sha256": toolchain_sha256,
            "actual_native_version_output": version,
            "target_execution_required": not native,
        }
        (prepared / "xsd-validator-manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
        rows = (f"{digest(prepared / name)}  {name}\n" for name in OUTPUT_FILES if name != CHECKSUMS)
        (prepared / CHECKSUMS).write_text("".join(rows), encoding="ascii")
        publish(prepared, output, fresh / "previous")
        print(json.dumps({"target": args.target, "binary": str(output / "xmllint"), "sha256": manifest["binary_sha256"]}))


if __name__ == "__main__":
    main()
