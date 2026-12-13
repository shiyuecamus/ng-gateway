"""Verify the current public SDK artefacts and the two real anonymous consumer journeys."""

from hashlib import sha256
import json
import re
import subprocess
import tomllib
from pathlib import Path
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import Request, urlopen

from check import ROOT, SHA256, exact_keys, require
from performance.reference_history import archived_release_inputs
from source_policy import OBLIGATIONS

from release.identity import PACKAGES, VERSION

REPOSITORY = "shiyuecamus/ng-gateway"
TAG = f"sdk-{VERSION}"
LINUX = {"linux/amd64", "linux/arm64"}
ROLES = ("southward", "northward", "budget")
CONSUMER_CASES = {"build", "install", "business", "same_database_restart", "rollback"}
DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
INDEX_TYPES = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json"
MANIFEST_TYPES = "application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json"
VERSION_LABEL = "org.opencontainers.image.version"
REVISION_LABEL = "org.opencontainers.image.revision"
UI_GITLINK_LABEL = "com.ng-gateway.ui.gitlink"


def request(url, headers=None):
    headers = dict(headers or {})
    authorization = headers.pop("Authorization", None)
    query = Request(url, headers=headers)
    if authorization is not None:
        query.add_unredirected_header("Authorization", authorization)
    with urlopen(query, timeout=20) as response:
        data = response.read(4 * 1024 * 1024 + 1)
        require(len(data) <= 4 * 1024 * 1024, "Public release metadata is unexpectedly large")
        return response.headers, data


def consumer_inputs(role, commit, version, *, staged):
    """Prepare exactly the sources which the detached consumer will compile."""
    require(role in ROLES and type(staged) is bool, "Unknown SDK consumer role or registry mode")
    fixture = Path("ng-gateway-xtask/tests/fixtures/policy/AR005/sdk_installation") / role
    listing = ["ls-tree", "-rz", "--name-only", commit] if commit else ["ls-files", "--cached", "-z"]
    paths = subprocess.check_output(["git", "--no-replace-objects", *listing, "--", str(fixture)],
                                    cwd=ROOT, timeout=30).decode().split("\0")[:-1]
    release = {}
    for path in paths:
        if commit:
            data = subprocess.check_output(["git", "--no-replace-objects", "cat-file", "blob", f"{commit}:{path}"],
                                           cwd=ROOT, timeout=30)
        else:
            data = (ROOT / path).read_bytes()
        release[Path(path).relative_to(fixture).as_posix()] = data
    exact_keys(release, {"Cargo.toml", "src/lib.rs"}, f"{role} standalone SDK consumer inputs")
    manifest = release["Cargo.toml"]
    dependencies = tomllib.loads(manifest.decode())["dependencies"]
    for name in ("ng-gateway-sdk", "ng-gateway-models"):
        if name == "ng-gateway-models" and name not in dependencies:
            continue
        require(dependencies.get(name) == f"={version}", f"Consumer lacks the exact {name} release")
        if staged:
            declaration = f'{name} = "={version}"'.encode()
            require(manifest.count(declaration) == 1, f"Ambiguous {name} staging declaration")
            replacement = f'{name} = {{ version = "={version}", registry = "sdk-stage" }}'
            manifest = manifest.replace(declaration, replacement.encode())
    compiled = {**release, "Cargo.toml": manifest}
    binding = {kind: {name: sha256(data).hexdigest() for name, data in files.items()}
               for kind, files in (("release", release), ("compiled", compiled))}
    return compiled, binding


def check_consumers(rows, index, children, *, commit, version, staged):
    """Match each recorded run to the immutable reference host and its real case outcomes."""
    coordinates = [(row["platform"], row["role"]) for row in rows]
    exact_keys(coordinates, {(platform, role) for platform in LINUX for role in ROLES}, "anonymous consumer runs")
    hosts = {}
    inputs = {role: consumer_inputs(role, commit, version, staged=staged)[1] for role in ROLES}
    for row in rows:
        platform, role = row["platform"], row["role"]
        require(row["anonymous"] is True and row["empty_cache"] is True
                and row["outside_workspace"] is True and row["index_digest"] == index
                and row["manifest_digest"] == children[platform]
                and row["consumer_inputs"] == inputs[role]
                and SHA256.fullmatch(row["resolved_serde"]["checksum"])
                and row["resolved_serde"]["source"] == "registry+https://github.com/rust-lang/crates.io-index"
                and row["resolved_serde"]["version"]
                and SHA256.fullmatch(row["consumer_lock_sha256"]),
                f"Anonymous {platform} {role} build or test host identity is missing")
        if role == "budget":
            require("host_run_id" not in row and SHA256.fullmatch(row["budget_host_sha256"]),
                    f"The {platform} storage exercise needs its own host, outside the installation")
            expected = {"build", "cross_image_storage"}
        else:
            require(row["host_run_id"] and hosts.setdefault(platform, row["host_run_id"]) == row["host_run_id"],
                    f"The two {platform} installed consumers did not use the same reference host")
            expected = CONSUMER_CASES
        outcomes = row["cases"]
        exact_keys(outcomes.keys(), expected, f"{platform} {role} business cases")
        for name, case in outcomes.items():
            require(type(case["exit_code"]) is int and case["exit_code"] == 0
                    and SHA256.fullmatch(case["result_sha256"]),
                    f"The {platform} {role} {name} case lacks a successful current result")


def frozen_commit(checkout=ROOT):
    """Resolve the actual release checkout, including the recorded UI gitlink."""
    commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=checkout, text=True, timeout=15).strip()
    require(not subprocess.check_output(["git", "status", "--porcelain", "--ignore-submodules=none"],
                                        cwd=checkout, timeout=15),
            "The source or UI checkout is not the clean frozen release commit")
    ui = subprocess.check_output(["git", "rev-parse", "HEAD:ng-gateway-ui"], cwd=checkout, text=True, timeout=15)
    require(ui == subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=checkout / "ng-gateway-ui",
                                           text=True, timeout=15),
            "The installed UI checkout differs from the frozen gitlink")
    return commit


def indexed_version(name, version):
    """Distinguish an available Cargo version from a registry error or ambiguous response."""
    try:
        _, data = request(f"https://index.crates.io/ng/-g/{name}")
    except HTTPError as error:
        if error.code == 404:
            return None
        raise
    entries = [json.loads(line) for line in data.splitlines()]
    matches = [entry for entry in entries if entry["vers"] == version]
    require(len(matches) <= 1 and all(entry["name"] == name for entry in matches),
            f"Ambiguous registry identity for {name} {version}")
    return matches[0] if matches else None


def check_public_crates(crates, *, version=VERSION):
    """Compare every actual approved archive to the public sparse Cargo index."""
    require(tuple(row["name"] for row in crates) == PACKAGES, "Missing or out-of-order public crate results")
    remaining = []
    for row in crates:
        name = row["name"]
        require(row["version"] == version and SHA256.fullmatch(row["sha256"]),
                f"Missing current {name} {version} crate checksum")
        try:
            entry = indexed_version(name, version)
        except OSError as error:
            remaining.append(f"{name} {version}: {error}")
            continue
        if entry is None or entry["cksum"] != row["sha256"] or entry["yanked"] is not False:
            remaining.append(f"{name} {version}: missing exact non-yanked checksum {row['sha256']}")
    require(not remaining, "Public crates.io archive checks are incomplete: " + ", ".join(remaining))


def public_registry():
    """Request anonymous pull access for the reference host repository."""
    query = urlencode({"service": "registry.docker.io", "scope": f"repository:{REPOSITORY}:pull"})
    _, grant = request(f"https://auth.docker.io/token?{query}")
    authorization = "Bearer " + json.loads(grant)["token"]
    return f"https://registry-1.docker.io/v2/{REPOSITORY}", authorization


def public_manifests(index, commit, *, tag=TAG, ui_commit=None):
    """Bind each immutable public Linux image configuration to the frozen source."""
    require(DIGEST.fullmatch(index), "Missing immutable public SDK OCI index")
    registry, authorization = public_registry()
    blob_url = f"{registry}/blobs"

    def manifest(reference, media, expected):
        headers, data = request(f"{registry}/manifests/{reference}", {"Authorization": authorization, "Accept": media})
        require(headers.get("Docker-Content-Digest") == expected and "sha256:" + sha256(data).hexdigest() == expected,
                f"Public Docker Hub manifest does not match {expected}")
        return data

    manifest(tag, INDEX_TYPES, index)
    index_bytes = manifest(index, INDEX_TYPES, index)
    actual = json.loads(index_bytes)
    linux = [(f"{row['platform']['os']}/{row['platform']['architecture']}", row["digest"])
             for row in actual["manifests"] if row.get("platform", {}).get("os") == "linux"]
    exact_keys((platform for platform, _ in linux), LINUX, "anonymous Docker Hub Linux manifests")
    children = dict(linux)
    require(all(DIGEST.fullmatch(value) for value in children.values()), "Missing public SDK platform manifest digest")
    manifests = {index: index_bytes}
    for platform, value in children.items():
        manifests[value] = manifest(value, MANIFEST_TYPES, value)
        config = json.loads(manifests[value])["config"]
        checksum, size = config["digest"], config["size"]
        require(DIGEST.fullmatch(checksum) and type(size) is int and size > 0,
                f"Missing public {platform} SDK configuration descriptor")
        _, config_bytes = request(f"{blob_url}/{checksum}", {"Authorization": authorization})
        require(len(config_bytes) == size and "sha256:" + sha256(config_bytes).hexdigest() == checksum,
                f"Public {platform} SDK configuration bytes differ from {checksum}")
        configuration = json.loads(config_bytes)
        require(f"{configuration.get('os')}/{configuration.get('architecture')}" == platform,
                f"Public {platform} SDK configuration names a different platform")
        runtime = configuration.get("config")
        labels = runtime.get("Labels") if isinstance(runtime, dict) else None
        require(isinstance(labels, dict) and labels.get(REVISION_LABEL) == commit,
                f"Public {platform} SDK image lacks revision {commit}")
        require(labels.get(VERSION_LABEL) == VERSION, f"Public {platform} SDK image has the wrong version")
        if ui_commit is not None:
            require(labels.get(UI_GITLINK_LABEL) == ui_commit, f"Public {platform} SDK image differs from its UI gitlink")
    return children, manifests, blob_url, authorization


def verify_publication(result, source_sha256):
    """Check published bytes by public lookup after the other current exits pass."""
    require(isinstance(result, dict),
            "Missing current public release results for the four crate checksums, dual Linux OCI and anonymous installation, restart and rollback")
    require(result["source_sha256"] == source_sha256, "The public release belongs to different product sources")
    image = result.get("image", {})
    index = image.get("index_digest", "")
    require(image.get("repository") == REPOSITORY and DIGEST.fullmatch(index), "Missing immutable public SDK OCI index")
    children = image.get("manifests", {})
    exact_keys(children.keys(), LINUX, "public SDK reference platforms")
    require(all(DIGEST.fullmatch(value) for value in children.values()), "Missing public SDK platform manifest digest")
    commit = frozen_commit()
    require(result["commit"] == commit, "The public release belongs to another frozen checkout")
    check_consumers(result.get("consumers", []), index, children, commit=commit, version=VERSION, staged=False)
    if "release_inputs_sha256" in result:
        from build_receipt import source_identity

        inputs, ui = archived_release_inputs(commit, PACKAGES)
        require(result["release_inputs_sha256"] == source_identity(inputs) and result["release_ui_commit"] == ui,
                "The recorded archive inputs or UI do not match the frozen release")
    check_public_crates(result.get("crates", []))
    actual, *_ = public_manifests(index, commit)
    require(actual == children, "Public Docker Hub platform digest differs from the tested reference host")
    return {identity for identity, (_, _, _, gates) in OBLIGATIONS.items() if "release" in gates}
