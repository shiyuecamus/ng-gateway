"""Build loopback-only libplctag variants and the offline EthernetIPSharp host."""

import hashlib
import json
from pathlib import Path
import platform
import shlex
import shutil
import subprocess
import tarfile

from common import FIXTURES, checkout, fetch, run, sha256, verify

EIP = FIXTURES / "ethernet-ip"
LISTENER = "f00627e1523c3ed5a6012dda6fde8191dd25ba1276d783b2b32fcddfc18b75c8"
LOOPBACK = "96d0af91e0f3f7388c5c00f51a983872b315130d210638e6d8c069cc233b7739"
SOCKET = "65f5ea8c1196f69282faa97a0b28ac45306ebb8a5b8858d23a116458615a2d82"
CIP_SPEC = "22b68c81b1f158317217c1f69cbd603b0bc9cda6b67d66b598cc5df210668323"
CIP_LICENSES = {
    "LICENSE-1.MPL": "fab3dd6bdab226f1c08630b1dd917e11fcb4ec5e1e020e2c16f83a0a13863e85",
    "LICENSE-2.LGPL": "0170f1600cc25d391210ddd5ce027c3916c88245cc3a110b2892cbdfd068a151",
}
# Direct and packed share the dispatcher. Only their accepted CLI tag types differ.
DIRECT_CIP = "48e60d3d1d8b5d6c388ec686e93e5d4e4727d9459bac60e593f43dead44daf00"
VARIANTS = {
    "counted": (
        ["counted.patch", "identity.patch"],
        "f062c71ca5649601c782d1faba2fa261f748625240065738d77c3caff2c935f6",
        "df88dc7a81eaaabcbedd7521e6a8e053e478177268dee15901900caf38d450fa",
    ),
    "direct": (
        ["direct.patch", "identity.patch", "direct-identity.patch"],
        DIRECT_CIP,
        "af6ed5f21770232be8ebfd15a70c30db91e105fcb8229aa4f03f08fab4e9b02b",
    ),
    "packed": (
        ["packed.patch", "identity.patch", "direct-identity.patch"],
        DIRECT_CIP,
        "ad63db5b853e61f95039a2f11786a23e6e3853a4a7e829d33225bb3891ada8f8",
    ),
}
LOGIX_FILES = {
    "qualification.json": "54db2ed24a14738877efea67bfe3cdc85e8930b0fd91da2cf10ae6cf493371b3",
    "qualification.patch": "1b3daac95693f5e1cfd731599a2830a5917a1ca681928e343b110d4b5e55b22a",
    "Program.cs": "b6a4b94bed761009cda753e818e1242053569f4ac5a0fa5eaa72ef669a06bec8",
    "UPSTREAM-LICENSE": "9c36708791f871dd68a825a2a7b7bc79c9592e43aed0c0875e46c94dd14022f0",
    "TemplatePeer.csproj": "91923021bf2343be4db5dd5f2785860209fb29b8ef876db5e6370ff36ca8d7ec",
    "NuGet.Config": "985e594791f1514503715fbbb8ff262a0c50f5b4d76158143db6ebebcea217b3",
    "sdk.sha512.json": "ecb5fb3119fd186515ae8d38072589b1285cf99b0a37a25bd23aa4c4ce938f7b",
}
PROJECTS = {"EthernetIPSharp." + name for name in ("Cip", "Logix", "Protocol", "Connections")}


def _patch(source: Path, patch: Path, digest: str) -> None:
    verify(patch, digest)
    run(["git", "apply", "--no-index", "--", patch], source)


def _build_cip(config: dict, work: Path, out: Path) -> None:
    fixture = EIP / "cip-scalar-reference"
    verify(fixture / "qualification.json", CIP_SPEC)
    spec = json.loads((fixture / "qualification.json").read_text())
    if config["cip_commit"] != spec["commit"]:
        raise ValueError("CIP commit differs from the qualified libplctag source")
    verify(fixture / "loopback.cmake", LISTENER)
    verify(fixture / "loopback.h", LOOPBACK)
    upstream = checkout("https://github.com/libplctag/libplctag.git", spec["commit"], work / "cip")
    for name, digest in {**spec["original_files"], **CIP_LICENSES}.items():
        verify(upstream / name, digest)
    for name, digest in CIP_LICENSES.items():
        verify(fixture / name, digest)
        shutil.copyfile(fixture / name, out / name)

    variants = {}
    for role, (patches, cip, main) in VARIANTS.items():
        root = work / role
        source = root / "source"
        shutil.copytree(upstream, source, ignore=shutil.ignore_patterns(".git"))
        for patch in patches:
            _patch(source, fixture / patch, spec["patches"][patch])
        files = {"src/tools/ab_server/cip.c": cip, "src/tools/ab_server/main.c": main}
        for path, digest in files.items():
            verify(source / path, digest)
        listener = source / "src/tools/ab_server/socket.c"
        verify(listener, SOCKET)
        run(["cmake", "-G", "Unix Makefiles", "-S", "source", "-B", "build",
             "-DCMAKE_BUILD_TYPE=MinSizeRel", "-DBUILD_EXAMPLES=OFF", "-DBUILD_TESTS=ON",
             "-DCMAKE_EXPORT_COMPILE_COMMANDS=ON",
             f"-DCMAKE_PROJECT_INCLUDE={fixture / 'loopback.cmake'}"], root)
        run(["cmake", "--build", "build", "--target", "ab_server", "--parallel", "2"], root)
        # An upstream CMake change must not silently revert the fixture to INADDR_ANY.
        commands = json.loads((root / "build/compile_commands.json").read_text())
        command, = (row["command"] for row in commands if Path(row["file"]) == listener)
        flags = shlex.split(command)
        guard = str(fixture / "loopback.h")
        dep = root / "build/src/tools/ab_server/CMakeFiles/ab_server.dir/socket.c.o.d"
        if flags[flags.index("-include") + 1] != guard or guard not in dep.read_text().replace("\\ ", " "):
            raise ValueError("libplctag listener was built without the loopback restriction")

        binary = out / f"cip-{role}-peer"
        shutil.copy(root / "build/bin_dist/ab_server", binary)
        variants[role] = {"binary": binary.name, "sha256": sha256(binary),
                          "source_files": files, "patches": patches, "licenses": CIP_LICENSES}
    if len({entry["sha256"] for entry in variants.values()}) != len(VARIANTS):
        raise ValueError("CIP variants produced identical executables")
    manifest = {**spec, "variants": variants, "fixture_spec_sha256": CIP_SPEC,
                "loopback_header_sha256": LOOPBACK, "listener_build_sha256": LISTENER,
                "socket_source_sha256": SOCKET}
    (out / "cip-reference.json").write_text(json.dumps(manifest, indent=2) + "\n")


def _logix_sdk(fixture: Path, version: str, work: Path, out: Path) -> tuple[str, str, dict]:
    system = {"Linux": "linux", "Darwin": "osx"}[platform.system()]
    arch = {"arm64": "arm64", "aarch64": "arm64", "x86_64": "x64"}[platform.machine()]
    rid = f"{system}-{arch}"
    digest = json.loads((fixture / "sdk.sha512.json").read_text())[rid]
    url = f"https://builds.dotnet.microsoft.com/dotnet/Sdk/{version}/dotnet-sdk-{version}-{rid}.tar.gz"
    sdk = out / "sdk"
    archive = work / "sdk.tar.gz"
    fetch(url, digest, archive)
    with tarfile.open(archive, "r:gz") as package:
        package.extractall(sdk, filter="data")

    for directory in ("cli", "temporary", "packages"):
        (out / directory).mkdir()
    env = {
        "DOTNET_ROOT": str(sdk), "DOTNET_CLI_HOME": str(out / "cli"),
        "HOME": str(out / "cli"), "TMPDIR": str(out / "temporary"),
        "NUGET_PACKAGES": str(out / "packages"), "NUGET_HTTP_CACHE_PATH": str(work / "http-cache"),
        "NUGET_PLUGINS_CACHE_PATH": str(work / "plugin-cache"),
        "DOTNET_MULTILEVEL_LOOKUP": "0", "DOTNET_CLI_TELEMETRY_OPTOUT": "1",
        "DOTNET_NOLOGO": "1", "DOTNET_CLI_WORKLOAD_UPDATE_NOTIFY_DISABLE": "1",
        "DOTNET_CLI_DO_NOT_USE_MSBUILD_SERVER": "1", "MSBUILDDISABLENODEREUSE": "1",
        "UseSharedCompilation": "false", "DOTNET_GENERATE_ASPNET_CERTIFICATE": "false",
    }
    actual = subprocess.check_output([sdk / "dotnet", "--version"], cwd=out, env=env,
                                     text=True, timeout=60)
    if actual.strip() != version:
        raise ValueError(f"Wrong SDK version {actual}")
    return rid, digest, env


def _check_projects(record: dict, expected: set[str]) -> None:
    libraries = record["libraries"]
    if any(dependency["type"] != "project" for dependency in libraries.values()):
        raise ValueError("External dependency in offline Logix build")
    if len(libraries) != len(expected) or {key.split("/")[0] for key in libraries} != expected:
        raise ValueError("Unexpected Logix assembly set")
    target, = record["targets"].values()
    if target.keys() != libraries.keys():
        raise ValueError("Changed Logix target resolution")


def _build_logix(config: dict, work: Path, out: Path) -> None:
    fixture = EIP / "logix-reference"
    for filename, digest in LOGIX_FILES.items():
        verify(fixture / filename, digest)
    spec = json.loads((fixture / "qualification.json").read_text())
    if spec["commit"] != config["logix_commit"] or spec["sdk_version"] != config["dotnet_sdk"]:
        raise ValueError("Unqualified EthernetIPSharp commit or SDK")

    upstream = checkout(spec["repository"], spec["commit"], work / "logix")
    source = work / "source"
    shutil.copytree(upstream, source, ignore=shutil.ignore_patterns(".git"))
    verify(source / "LICENSE", LOGIX_FILES["UPSTREAM-LICENSE"])
    verify(source / "src/Directory.Build.props",
           "96270c1609958c1e00ce6055d9725429b4176ff2af2dce6e1bec6eca055ea578")
    for name, digests in spec["files"].items():
        verify(source / name, digests["original"])
    _patch(source, fixture / "qualification.patch", LOGIX_FILES["qualification.patch"])
    for name, digests in spec["files"].items():
        verify(source / name, digests["qualified"])

    rid, digest, env = _logix_sdk(fixture, spec["sdk_version"], work, out)
    dotnet = out / "sdk/dotnet"
    host = work / "host"
    host.mkdir()
    for filename in ("TemplatePeer.csproj", "Program.cs"):
        shutil.copyfile(fixture / filename, host / filename)
    shutil.copyfile(fixture / "NuGet.Config", work / "NuGet.Config")
    project = "host/TemplatePeer.csproj"
    locks = list((source / "src").glob("*/packages.lock.json"))
    run([dotnet, "restore", project, "--configfile", "NuGet.Config", "--disable-parallel",
         "--no-cache", "--disable-build-servers", "-m:1", *(["--locked-mode"] if locks else [])],
        work, env=env)
    assets = host / "obj/project.assets.json"
    resolution = json.loads(assets.read_text())
    _check_projects(resolution, PROJECTS)
    restore = resolution["project"]["restore"]
    if (restore.get("sources") or any((out / "packages").iterdir())
            or restore["configFilePaths"] != [str(work / "NuGet.Config")]):
        raise ValueError("Logix restore used an external package source")
    asset_digest = sha256(assets)
    run([dotnet, "build", project, "-c", "Release", "--no-restore", "--nologo", "-v:q", "-m:1",
         "--disable-build-servers"], work, env=env)
    verify(assets, asset_digest)

    # The browser launches the pinned SDK directly and checks every assembly sibling.
    outputs = out / "artifacts"
    shutil.copytree(host / "bin/Release/net8.0", outputs)
    shutil.copyfile(fixture / "UPSTREAM-LICENSE", outputs / "UPSTREAM-LICENSE")
    _check_projects(json.loads((outputs / "TemplatePeer.deps.json").read_text()),
                    PROJECTS | {"TemplatePeer"})
    expected = {"TemplatePeer", "TemplatePeer.deps.json", "TemplatePeer.runtimeconfig.json",
                "TemplatePeer.dll", "TemplatePeer.pdb", "UPSTREAM-LICENSE"}
    expected.update(f"{name}.{ext}" for name in PROJECTS for ext in ("dll", "pdb", "xml"))
    files = {path.name: sha256(path) for path in outputs.iterdir()}
    if files.keys() != expected:
        raise ValueError(f"Unexpected managed output set: {files.keys() ^ expected}")
    cohort = hashlib.sha256(json.dumps(files, sort_keys=True).encode()).hexdigest()
    manifest = {
        "qualified": {"directory": str(outputs), "files": files, "cohort": cohort},
        "toolchain": {"dotnet": str(dotnet), "sha256": sha256(dotnet), "version": spec["sdk_version"],
                      "rid": rid, "archive_sha512": digest},
        "source": {"commit": spec["commit"], "program_sha256": LOGIX_FILES["Program.cs"],
                   "qualification_sha256": LOGIX_FILES["qualification.json"],
                   "patch_sha256": LOGIX_FILES["qualification.patch"], "files": spec["files"]},
    }
    (out / "reference-manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")


def build(name: str, config: dict, work: Path, out: Path) -> None:
    """Produce three independently patched scalar servers and a managed Logix server."""
    _build_cip(config, work, out)
    _build_logix(config, work, out)
