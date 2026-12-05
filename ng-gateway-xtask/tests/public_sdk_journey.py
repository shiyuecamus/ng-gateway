"""Build empty-cache Linux consumers and run them against the anonymously fetched public SDK host."""

import io
import json
import os
import re
import subprocess
import sys
import tarfile
import tomllib
from contextlib import nullcontext
from hashlib import sha256
from pathlib import Path
from shutil import copyfile
from tempfile import TemporaryDirectory
from urllib.parse import urlencode
from urllib.request import Request, urlopen

from check import ROOT, digest, exact_keys, require
from native_protocol_fixtures import MOSQUITTO
from release.public_release import DIGEST, INDEX_TYPES, PACKAGES, VERSION, publication_commit, request
from sdk_reference_oci import anonymous_docker, blob_path, pin_images, replay_images
from release.sdk_staging import check_archived_sources, registry

FIXTURES = ROOT / "ng-gateway-xtask/tests/fixtures/policy/AR005/sdk_installation"
CRATES_IO = "registry+https://github.com/rust-lang/crates.io-index"
ROLES = ("southward", "northward")
ARCHITECTURES = {"amd64": ("x86_64", 62), "arm64": ("aarch64", 183)}


def identity(value):
    return sha256(json.dumps(value, sort_keys=True, separators=(",", ":")).encode()).hexdigest()


def package_checksums(packages, commit, sources, *, version=VERSION, header="abi/ng_gateway_plugin_v1.h"):
    """Use the actual clean Cargo archives from the exact checkout under acceptance."""
    checksums = check_archived_sources(packages, sources, version=version, header=header)
    for name in PACKAGES:
        stem = f"{name}-{version}"
        path = packages / (stem + ".crate")
        with tarfile.open(path) as archive, archive.extractfile(f"{stem}/.cargo_vcs_info.json") as source:
            vcs = json.load(source)
        require(
            vcs["git"]["sha1"] == commit
            and not vcs["git"].get("dirty", False)
            and vcs["path_in_vcs"] == name,
            f"The {stem} archive belongs to different or uncommitted release sources",
        )
        require(digest(path) == checksums[name], f"The {stem} archive changed during verification")
    return checksums


def resolve_compilers(commit=None, *, staging_source=None):
    """Resolve each compiler to its child manifest in the pinned toolchain index."""
    require((commit is None) != (staging_source is None), "Select exactly one compiler source identity")

    def input_bytes(name):
        if staging_source is not None:
            return (staging_source / name).read_bytes()
        return subprocess.check_output(["git", "--no-replace-objects", "show", f"{commit}:{name}"],
                                       cwd=ROOT, timeout=20)

    (value,) = [
        line.removeprefix("ARG RUST_VERSION=")
        for line in input_bytes("deploy/docker/gateway.Dockerfile").decode().splitlines()
        if line.startswith("ARG RUST_VERSION=")
    ]
    toolchain = tomllib.loads(input_bytes("rust-toolchain.toml").decode())["toolchain"]["channel"]
    tag, marker, checksum = value.partition("@sha256:")
    require(
        marker and tag == f"{toolchain}-bookworm" and len(bytes.fromhex(checksum)) == 32,
        "The Linux compiler image must pin the delivered Rust toolchain",
    )
    index = f"sha256:{checksum}"
    query = urlencode({"service": "registry.docker.io", "scope": "repository:library/rust:pull"})
    _, grant = request(f"https://auth.docker.io/token?{query}")
    _, contents = request(f"https://registry-1.docker.io/v2/library/rust/manifests/{index}", {
        "Authorization": "Bearer " + json.loads(grant)["token"], "Accept": INDEX_TYPES,
    })
    require("sha256:" + sha256(contents).hexdigest() == index, "The actual Rust compiler index changed")
    linux = [(row["platform"]["architecture"], row["digest"])
             for row in json.loads(contents)["manifests"]
             if row.get("platform", {}).get("os") == "linux"
             and row["platform"]["architecture"] in ARCHITECTURES]
    exact_keys((arch for arch, _ in linux), set(ARCHITECTURES), "approved Linux compiler manifests")
    require(all(DIGEST.fullmatch(child) for _, child in linux), "A Linux compiler manifest digest is invalid")
    return {arch: f"docker.io/library/rust@{child}" for arch, child in linux}


def build_consumers(work, docker, compiler, arch, checksums, commit, version, *,
                    staging_index=None, staging_source=None):
    """Bind only each detached sample source into the compiler container."""
    modules = work / "modules" / f"linux_{arch}"
    modules.mkdir(parents=True)
    cpu, machine = ARCHITECTURES[arch]
    consumers = {}
    for role in ROLES:
        crate = work / f"linux-{arch}-{role}"
        prefix = (FIXTURES / role).relative_to(ROOT)
        if staging_source is not None:
            require(staging_index is not None, "Public consumers need the frozen Git source")
            paths = subprocess.check_output(["git", "--no-replace-objects", "ls-files", "--cached", "-z",
                                             "--", str(prefix)], cwd=staging_source, timeout=30)
        else:
            paths = subprocess.check_output(["git", "--no-replace-objects", "ls-tree", "-rz", "--name-only",
                                             commit, "--", str(prefix)], cwd=ROOT, timeout=30)
        sources = {}
        for name in paths.decode().split("\0")[:-1]:
            relative = Path(name).relative_to(prefix)
            if staging_source is not None:
                data = (staging_source / name).read_bytes()
            else:
                data = subprocess.check_output(["git", "--no-replace-objects", "cat-file", "blob", f"{commit}:{name}"],
                                               cwd=ROOT, timeout=30)
            destination = crate / relative
            destination.parent.mkdir(parents=True, exist_ok=True)
            with destination.open("xb") as output:
                output.write(data)
            sources[relative.as_posix()] = sha256(data).hexdigest()
        require({"Cargo.toml", "src/lib.rs"} <= sources.keys(), f"Missing frozen {role} consumer")
        home = crate / "cargo-home"
        home.mkdir()
        require(
            not any(home.iterdir()) and not (crate / "target").exists() and not (crate / ".cargo").exists(),
            f"The {role} Linux consumer must start in a fresh Cargo environment",
        )
        original_files = sources.copy()
        network = []
        if staging_index is not None:
            manifest = crate / "Cargo.toml"
            contents = manifest.read_text()
            for name in ("ng-gateway-sdk", "ng-gateway-models"):
                contents = contents.replace(f'{name} = "={version}"',
                                            f'{name} = {{ version = "={version}", registry = "sdk-stage" }}')
            manifest.write_text(contents)
            sources["Cargo.toml"] = digest(manifest)
            (crate / ".cargo").mkdir()
            (crate / ".cargo/config.toml").write_text(f'[registries.sdk-stage]\nindex = "{staging_index}"\n')
            if sys.platform == "linux":
                network = ["--network", "host"]
        container = subprocess.check_output(
            docker
            + [
                "create",
                "--platform",
                f"linux/{arch}",
                *network,
                "--user",
                f"{os.getuid()}:{os.getgid()}",
                "--mount",
                f"type=bind,src={crate},dst=/source",
                "--workdir",
                "/source",
                "--env",
                "CARGO_HOME=/source/cargo-home",
                "--env",
                "CARGO_BUILD_JOBS=2",
                "--env",
                "CARGO_REGISTRIES_CRATES_IO_PROTOCOL=sparse",
                compiler,
                "/bin/bash",
                "-ceu",
                'test "$(uname -m)" = "$1"; cargo generate-lockfile; cargo build --release --locked --quiet; uname -m',
                "phase01",
                cpu,
            ],
            text=True,
            timeout=120,
        ).strip()
        require(re.fullmatch(r"[0-9a-f]{64}", container), "Docker omitted the owned SDK compiler container")
        try:
            output = subprocess.check_output(
                docker + ["start", "--attach", container], text=True, timeout=1500
            ).strip()
        finally:
            subprocess.run(
                docker + ["rm", "--force", container], check=True, stdout=subprocess.DEVNULL, timeout=20
            )
        require(output == cpu, f"The {role} SDK compiler did not run under linux/{arch}")
        lock = crate / "Cargo.lock"
        packages = tomllib.loads(lock.read_text())["package"]
        expected_sources = {CRATES_IO} if staging_index is None else {staging_index, f"registry+{staging_index}"}
        for name, checksum in checksums.items():
            (package,) = [entry for entry in packages if entry["name"] == name]
            require(
                package["source"] in expected_sources
                and package["version"] == version
                and package["checksum"] == checksum,
                f"The {role} Linux consumer resolved another {name} {version} archive",
            )
        lib = f"libphase01_sdk_{role}_consumer.so"
        artifact = crate / "target" / "release" / lib
        with artifact.open("rb") as source:
            data = source.read(20)
        require(
            data[:6] == b"\x7fELF\x02\x01" and int.from_bytes(data[18:20], "little") == machine,
            f"The {role} SDK library has the wrong ELF machine for linux/{arch}",
        )
        copyfile(artifact, modules / lib)
        require(
            all(digest(crate / name) == checksum for name, checksum in sources.items()),
            f"The {role} package modified its isolated source",
        )
        consumers[role] = {
            "inputs_sha256": original_files,
            "lock_sha256": digest(lock),
            "module_sha256": digest(modules / lib),
        }
        if staging_index is not None:
            consumers[role]["staged_manifest_sha256"] = sources["Cargo.toml"]
    (modules / "staging.json").write_text(json.dumps({"consumers": consumers}))
    return consumers


def pull_empty_archive(path, manifests, blob_url, authorization):
    """Download every original Linux blob into a new archive without an image cache."""
    descriptors = {}
    with tarfile.open(path, mode="x") as archive:
        for digest_value, raw in manifests.items():
            entry = tarfile.TarInfo(blob_path(digest_value))
            entry.size = len(raw)
            archive.addfile(entry, io.BytesIO(raw))
            manifest = json.loads(raw)
            for source in (manifest.get("config"), *manifest.get("layers", [])):
                if source is not None:
                    value, size = source["digest"], source["size"]
                    require(
                        type(size) is int and size > 0 and descriptors.setdefault(value, size) == size,
                        "The OCI index has inconsistent blob sizes",
                    )
        for value, size in descriptors.items():
            entry = tarfile.TarInfo(blob_path(value))
            entry.size = size
            request = Request(f"{blob_url}/{value}")
            request.add_unredirected_header("Authorization", authorization)
            with urlopen(request, timeout=45) as response:
                # The OCI loader also hashes the exact configuration/layer bytes before use.
                archive.addfile(entry, response)
                require(not response.read(1), f"Public OCI blob {value} exceeds its descriptor size")


def consumer_cases(role, run, build):
    """Retain compact case digests from the process, field peer and broker readbacks."""
    values = {
        "build": build,
        "install": {"module_sha256": run["installed"][role], "host_sha256": run["host_sha256"]},
        "business": {
            "samples": run["samples"],
            "physical_writes": run["physical_writes"],
            "broker_acknowledged": run["broker_acknowledged"],
        },
        "same_database_restart": {
            key: run[key]
            for key in ("installation_sha256", "same_sqlite", "operation_id", "same_operation_on_replay")
        },
        "rollback": {
            key: run[key]
            for key in ("rollback_run_id", "installation_sha256", "restore_matched_installation")
        },
    }
    return {case: {"exit_code": 0, "result_sha256": identity(result)} for case, result in values.items()}


def exercise(peer, checksums, index, children, manifests, blob_url, authorization, *, release_commit=None,
             version=VERSION, retained_workspace=None, local_archive=None, staged_packages=None):
    """Run the exact pulled hosts and separately compiled public Cargo roles."""
    context = (nullcontext(retained_workspace) if retained_workspace is not None
               else TemporaryDirectory(prefix="phase01-public-sdk-"))
    with context as directory:
        work = Path(directory).resolve()
        require(
            not work.is_relative_to(ROOT) and work.is_dir() and not any(work.iterdir()),
            "Public SDK consumers need an empty directory outside the Gateway workspace",
        )
        archive = local_archive
        if archive is None:
            archive = work / "public.oci.tar"
            pull_empty_archive(archive, manifests, blob_url, authorization)
        docker = anonymous_docker(work)
        images = pin_images(archive, index, docker)
        commit = release_commit or publication_commit()
        compilers = resolve_compilers(commit)
        index_context = nullcontext((None, checksums))
        if local_archive is not None:
            require(staged_packages is not None, "Local journeys need the staged Cargo archives")
            registry_host = "127.0.0.1" if sys.platform == "linux" else "host.docker.internal"
            index_context = registry(staged_packages, advertised_host=registry_host)
        with index_context as (staging_index, served):
            require(served == checksums, "The staging registry served another package batch")
            builds = {arch: build_consumers(work, docker, compilers[arch], arch, checksums, commit, version,
                                             staging_index=staging_index)
                      for arch in ARCHITECTURES}
        runs = replay_images(docker, work, peer, MOSQUITTO, images, work / "modules", version=version, commit=commit)
        consumers = []
        for run in runs:
            platform = run["platform"]
            for role, built in builds[platform.split("/", 1)[1]].items():
                consumers.append(
                    {
                        "platform": platform,
                        "role": role,
                        "anonymous": True,
                        "empty_cache": True,
                        "outside_workspace": True,
                        "index_digest": index,
                        "manifest_digest": children[platform],
                        "consumer_source_sha256": identity(built["inputs_sha256"]),
                        "consumer_lock_sha256": built["lock_sha256"],
                        "host_run_id": run["host_run_id"],
                        "cases": consumer_cases(role, run, built),
                    }
                )
        if retained_workspace is not None:
            with (work / "journey-results.json").open("x") as output:
                json.dump({"version": version, "commit": commit, "crates": checksums, "index": index,
                           "children": children, "compilers": compilers, "builds": builds, "runs": runs,
                           "consumers": consumers}, output, sort_keys=True, indent=2)
                output.write("\n")
        return consumers
