#!/usr/bin/env python3
"""Build the pinned, self-contained XSD backend for one explicit gateway target."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import tarfile
import tempfile
import urllib.request

VERSION = "2.15.4"
SOURCE_SHA256 = "98087fd181d9070724f3fbc65c7377db03038eb92bd882374daff44940138821"
SOURCE_URL = f"https://download.gnome.org/sources/libxml2/2.15/libxml2-{VERSION}.tar.xz"
TARGETS = {
    "aarch64-apple-darwin": ("Darwin", "arm64"),
    "x86_64-apple-darwin": ("Darwin", "x86_64"),
    "aarch64-unknown-linux-gnu": ("Linux", "aarch64"),
    "x86_64-unknown-linux-gnu": ("Linux", "x86_64"),
}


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


def verify_target(binary, target):
    """The actual ELF/Mach-O header must match the selected OS and CPU before packaging."""
    with binary.open("rb") as stream:
        header = stream.read(64)
    if "linux" in target:
        expected = 183 if target.startswith("aarch64-") else 62
        valid = header[:6] == b"\x7fELF\x02\x01" and int.from_bytes(header[18:20], "little") == expected
    else:
        expected = 0x0100000C if target.startswith("aarch64-") else 0x01000007
        valid = header[:4] == b"\xcf\xfa\xed\xfe" and int.from_bytes(header[4:8], "little") == expected
    if not valid:
        raise RuntimeError("built XSD validator header does not match its explicit target")


def main():
    """Stage an explicit-target binary, retained license and complete build provenance."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True, choices=sorted(TARGETS))
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--source-archive", type=Path)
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
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    work = output / "build"
    work.mkdir(exist_ok=True)
    archive = args.source_archive.resolve() if args.source_archive else work / f"libxml2-{VERSION}.tar.xz"
    if not archive.is_file():
        if args.source_archive:
            parser.error("explicit source archive does not exist")
        with urllib.request.urlopen(SOURCE_URL, timeout=30) as response, tempfile.NamedTemporaryFile(dir=work, delete=False) as temporary:
            temporary_path = Path(temporary.name)
            try:
                size = 0
                while chunk := response.read(65536):
                    size += len(chunk)
                    if size > 8 * 1024 * 1024:
                        raise RuntimeError("source archive exceeds its fixed admission limit")
                    temporary.write(chunk)
                temporary.flush()
                os.fsync(temporary.fileno())
            except BaseException:
                temporary_path.unlink(missing_ok=True)
                raise
        if digest(temporary_path) != SOURCE_SHA256:
            temporary_path.unlink()
            raise RuntimeError("downloaded XSD backend source digest mismatch")
        temporary_path.replace(archive)
    if digest(archive) != SOURCE_SHA256:
        raise RuntimeError("XSD backend source digest mismatch")
    with tempfile.TemporaryDirectory(prefix="qualified-",dir=work) as directory:
        fresh=Path(directory)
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
        if args.cmake_toolchain:
            options.append(f"-DCMAKE_TOOLCHAIN_FILE={args.cmake_toolchain.resolve()}")
        run(["cmake", "-S", str(source), "-B", str(build), *options])
        run(["cmake", "--build", str(build), "--target", "xmllint", "-j", str(args.jobs)])
        binary = build / "xmllint"
        verify_target(binary,args.target)
        version = None
        if native:
            result = subprocess.run([str(binary), "--version"], check=True, capture_output=True, text=True)
            version = result.stdout + result.stderr
            if "libxml version 21504" not in version:
                raise RuntimeError("built backend does not identify the pinned libxml version")
        staged = output / "xmllint"
        shutil.copy2(binary, staged)
        staged.chmod(0o755)
        shutil.copy2(source / "Copyright", output / "libxml2-Copyright")
        manifest = {
            "version": VERSION, "target": args.target, "source_url": SOURCE_URL,
            "source_sha256": SOURCE_SHA256, "binary_sha256": digest(staged),
            "license_sha256": digest(output / "libxml2-Copyright"),
            "cmake_options": options,
            "toolchain_sha256": digest(args.cmake_toolchain) if args.cmake_toolchain else None,
            "actual_native_version_output": version,
            "target_execution_required": not native,
        }
        (output / "xsd-validator-manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
        print(json.dumps({"target": args.target, "binary": str(staged), "sha256": manifest["binary_sha256"]}))


if __name__ == "__main__":
    main()
