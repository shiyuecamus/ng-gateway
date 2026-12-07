"""Verify the current public SDK artefacts and the two real anonymous consumer journeys."""

from hashlib import sha256
import json
import re
import subprocess
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import Request, urlopen

from check import ROOT, SHA256, exact_keys, read_ledger, require
from release.frozen_product import archived_release_inputs, verify_frozen_ancestor
from source_policy import OBLIGATIONS

PACKAGES = ("ng-gateway-error", "ng-gateway-models", "ng-gateway-plugin-wire", "ng-gateway-sdk")
VERSION = "0.2.0"
REPOSITORY = "shiyuecamus/ng-gateway"
TAG = "sdk-0.2.0"
LINUX = {"linux/amd64", "linux/arm64"}
ROLES = {"southward", "northward"}
CONSUMER_CASES = {"build", "install", "business", "same_database_restart", "rollback"}
DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
INDEX_TYPES = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json"
MANIFEST_TYPES = "application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json"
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


def check_consumers(rows, index, children):
    """Match each recorded run to the immutable reference host and its real case outcomes."""
    coordinates = [(row["platform"], row["role"]) for row in rows]
    exact_keys(coordinates, {(platform, role) for platform in LINUX for role in ROLES}, "anonymous consumer runs")
    hosts = {}
    for row in rows:
        platform, role = row["platform"], row["role"]
        require(row["anonymous"] is True and row["empty_cache"] is True
                and row["outside_workspace"] is True and row["index_digest"] == index
                and row["manifest_digest"] == children[platform]
                and SHA256.fullmatch(row["consumer_source_sha256"])
                and SHA256.fullmatch(row["consumer_lock_sha256"]) and row["host_run_id"],
                f"Anonymous {platform} {role} build or test host identity is missing")
        require(hosts.setdefault(platform, row["host_run_id"]) == row["host_run_id"],
                f"The two {platform} consumers did not use the same reference host")
        outcomes = row["cases"]
        exact_keys(outcomes.keys(), CONSUMER_CASES, f"{platform} {role} business cases")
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


def publication_commit():
    """Resolve the actual published revision while later approval files evolve."""
    release = read_ledger()["effective_scope"]["public_sdk_release"]
    approved = release.get("frozen_commit")
    return frozen_commit() if approved is None else verify_frozen_ancestor(approved)


def download_packages(directory):
    """Fetch the registry's original archive bytes without a Cargo cache."""
    directory.mkdir()
    for name in PACKAGES:
        filename = f"{name}-{VERSION}.crate"
        _, contents = request(f"https://static.crates.io/crates/{name}/{filename}")
        with (directory / filename).open("xb") as output:
            output.write(contents)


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
    check_consumers(result.get("consumers", []), index, children)
    commit = publication_commit()
    require(result["source_commit"] == commit, "The public release belongs to another frozen checkout")
    if "release_inputs_sha256" in result:
        from build_receipt import source_identity

        inputs, ui = archived_release_inputs(commit, PACKAGES)
        require(result["release_inputs_sha256"] == source_identity(inputs) and result["release_ui_commit"] == ui,
                "The recorded archive inputs or UI do not match the frozen release")
    check_public_crates(result.get("crates", []))
    actual, *_ = public_manifests(index, commit)
    require(actual == children, "Public Docker Hub platform digest differs from the tested reference host")
    return {identity for identity, (_, _, _, gates) in OBLIGATIONS.items() if "release" in gates}
