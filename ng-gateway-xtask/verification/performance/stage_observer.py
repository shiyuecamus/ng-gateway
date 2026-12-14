#!/usr/bin/env python3.13
"""Place the registered performance observers in the approved Git baseline."""

import argparse
from hashlib import file_digest, sha256
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory

POLICY = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(POLICY))
from evidence import ROOT, digest, require, unique_object
from build_receipt import source_identity
from performance.paired_receipt import FROZEN_ABI_HEADER, approved_baseline, inside, source_input

PRODUCT_REVISION = "f96e681e65d67238898affaa2caae858a83c048b"
TOOLS_REVISION = "51944fdf1240f6549b9e3b91f0a505e138d261b4"
TOOL_WORKLOAD_BLOB = "fe550b7ace506f1825a018be61c2282505b960d2"
PRODUCT_WORKLOAD_BLOB = "8c44c4fc5e5bf8e83fc0934b9b2d0c0db42a0497"
CURRENT_OBSERVERS = Path("ng-gateway-xtask/verification/performance")
# Original common overlay, before workload-specific observers or the 100k repair.
INGRESS_BEFORE = "4da36763c20d13b1ff73fd6e266001b7080b1d32fbf53b4feb827ee486e64ffa"
INGRESS_AFTER = "a75a26a1408dedc74762942d65e2fc7b69bab455ede415d96c17116d59551036"

INGRESS_PREIMAGES = {
    "ng-gateway-core/src/lib.rs",
    "ng-gateway-core/Cargo.toml",
    "ng-gateway-core/src/southward/ingress/collection.rs",
    "ng-gateway-bin/Cargo.toml",
    "ng-gateway-bin/src/main.rs",
}
INGRESS_WORKLOADS = {"zero_rules", "fan_out", "websocket", "snapshot", "native_abi", "sparse_dirty", "fixed_dirty"}
CANCELLATION_REPAIR_FILES = {"ng-gateway-core/src/collector.rs", "ng-gateway-sdk/src/collection.rs"}


def git(checkout, *args):
    """Run Git against just the named repository or measurement checkout."""
    return subprocess.check_output(["git", "--no-replace-objects", *args], cwd=checkout, timeout=90)


def frozen_workloads(revision, blob):
    """Read the immutable registry only if its object belongs to the recorded Git tree."""
    tree = git(ROOT, "ls-tree", "-rz", revision)
    require(any(record.partition(b"\t")[0].endswith(b" blob " + blob.encode("ascii"))
                for record in tree.split(b"\0")), "The frozen performance registry is absent from its Git tree")
    return json.loads(git(ROOT, "cat-file", "blob", blob), object_pairs_hook=unique_object)


def current_recipe(workloads):
    """Rebind the archived observer filenames without changing workload settings."""
    recipe = workloads["baseline_reference"]
    repair = recipe["zero_rules_cancellation_repair"]
    return {
        **{k: value for k, value in workloads.items() if k not in ("phase", "baseline_work")},
        "baseline_reference": {
            **recipe,
            "zero_rules_cancellation_repair": {**repair, "patch": str(CURRENT_OBSERVERS / "archive" / Path(repair["patch"]).name)},
            "observer_sources": {
                scope: git(ROOT, "rev-parse", f"{TOOLS_REVISION}:{name}").decode().strip() if name.endswith(".patch") else name
                for scope, name in recipe["observer_sources"].items()
            },
        },
    }


def archived_ingress():
    """Read a fixed reference overlay and bind its authored preimage and measured postimage."""
    directory = Path(__file__).resolve().with_name("archive")
    raw = (directory / "ingress.json").read_bytes()
    require(sha256(raw).hexdigest() == "3aff0c30bd3fea1ceeeaa26cdb1954399a79e766095d1c24c9bd4b907474614d",
            "Frozen ingress feature manifest changed")
    archived = json.loads(raw, object_pairs_hook=unique_object)
    require(archived["schema_version"] == 1 and archived["verification_revision"] == TOOLS_REVISION
            and archived["p01_product_revision"] == PRODUCT_REVISION
            and archived["p00_commit"] == approved_baseline(current_recipe(frozen_workloads(TOOLS_REVISION, TOOL_WORKLOAD_BLOB))),
            "The original ingress overlay belongs to a different Git tree")
    before, after = archived["before_sha256"], archived["after_sha256"]
    require(set(before) == INGRESS_PREIMAGES
            and set(after) == INGRESS_PREIMAGES | {"ng-gateway-core/src/performance_observer.rs"}
            and source_identity(before) == INGRESS_BEFORE and source_identity(after) == INGRESS_AFTER,
            "The common ingress overlay differs from its measured preimage or postimage")
    script = git(ROOT, "cat-file", "blob", archived["original_tool_blob"])
    original_tools = git(ROOT, "ls-tree", "-r", TOOLS_REVISION)
    require(any(row.partition(b"\t")[0].endswith(b" blob " + archived["original_tool_blob"].encode())
                and row.endswith(b"/performance/stage_observer.py") for row in original_tools.splitlines())
            and sha256(script).hexdigest() == archived["original_tool_sha256"],
            "The original ingress staging program changed")
    observer = "ng-gateway-core/src/performance_observer.rs"
    fragment = git(ROOT, "cat-file", "blob", f"{PRODUCT_REVISION}:{observer}")
    require(sha256(fragment).hexdigest() == after[observer],
            "The common ingress overlay differs from its measured preimage or postimage")
    path = directory / "ingress-observer.patch"
    patch = path.read_bytes()
    require(archived["patch"].endswith("-" + path.name)
            and sha256(patch).hexdigest() == archived["patch_sha256"]
            == "29a4f19de4994c5128b3e28bd66f08824e9d5898f79d81efd2a40e71763a96f0",
            "The archived ingress patch bytes changed")
    return patch, before, after


def apply(destination):
    """Restore the frozen ingress bytes to the original baseline source only."""
    patch, before, after = archived_ingress()
    observer = "ng-gateway-core/src/performance_observer.rs"
    trace = destination / observer
    if trace.exists() or trace.is_symlink():
        raise FileExistsError(trace)
    require(all(digest(destination / name) == value for name, value in before.items()),
            "The common ingress overlay differs from its measured preimage or postimage")
    environment = {**os.environ, "GIT_CEILING_DIRECTORIES": str(destination.parent)}
    for action in ("--check", "--apply"):
        subprocess.run(["git", "apply", action, "-"], input=patch, cwd=destination,
                       env=environment, check=True, timeout=30)
    require(all(digest(destination / name) == value for name, value in after.items()),
            "The common ingress overlay differs from its measured preimage or postimage")
    return {"observer_sha256": after[observer], "before_sha256": before, "after_sha256": after}


def cancellation_repair_patch(registry):
    """Locate the approved two-file reference cancellation patch by its original registration."""
    repair = registry["baseline_reference"]["zero_rules_cancellation_repair"]
    require(set(repair) == {"points", "patch", "sha256"} and repair["points"] == [100_000],
            "The original zero-rule cancellation registration changed")
    patch = inside(repair["patch"])
    require(patch.is_file() and digest(patch) == repair["sha256"],
            "The recorded reference cancellation repair changed")
    return patch


def observer_patches(registry, scope, *, cancellation_repair=False):
    """Resolve the registered patch bytes from the original verification tools."""
    original = frozen_workloads(TOOLS_REVISION, TOOL_WORKLOAD_BLOB)
    require(registry["baseline_reference"] == current_recipe(original)["baseline_reference"],
            "The historical baseline observer selection changed")
    reference = original["baseline_reference"]
    sources = reference["observer_sources"]
    patches = []
    if scope != "zero_rules":
        scopes = ("websocket", "snapshot") if scope == "snapshot" else (scope,)
        patches = [git(ROOT, "cat-file", "blob", f"{TOOLS_REVISION}:{sources[name]}") for name in scopes]
    if cancellation_repair:
        require(scope in {"zero_rules", "fixed_dirty"}, "Cancellation repair is not registered for this workload")
        repair = reference["zero_rules_cancellation_repair"]
        patch = git(ROOT, "cat-file", "blob", f"{TOOLS_REVISION}:{repair['patch']}")
        require(sha256(patch).hexdigest() == digest(cancellation_repair_patch(registry)) == repair["sha256"],
                "The frozen cancellation repair changed")
        patches.append(patch)
    return patches


def baseline_sources(registry, scope, *, cancellation_repair=False):
    """Recreate the approved observer postimage from the pinned Git tree."""
    commit = approved_baseline(registry)
    resolved = subprocess.check_output(["git", "rev-parse", "--verify", f"{commit}^{{commit}}"],
                                       cwd=ROOT, text=True, timeout=15).strip()
    require(resolved == commit, "The workload needs the immutable approved baseline commit")
    patches = observer_patches(registry, scope, cancellation_repair=cancellation_repair)
    with TemporaryDirectory(prefix="foundation-observer-input-") as temporary:
        source = Path(temporary)
        paths = set()
        repair_hash = registry["baseline_reference"]["zero_rules_cancellation_repair"]["sha256"] if cancellation_repair else None
        for patch in patches:
            changes = subprocess.check_output(["git", "apply", "--numstat", "-z", "-"],
                                              input=patch, cwd=source, timeout=15)
            rows = changes.split(b"\0")
            require(rows[-1] == b"" and len(rows) > 1, "The baseline observer patch has no paths")
            affected = set()
            for row in rows[:-1]:
                name = row.split(b"\t", 2)[-1].decode()
                path = Path(name)
                manifest = scope in {"websocket", "snapshot"} and name in {
                    "ng-gateway-bin/Cargo.toml", "ng-gateway-web/Cargo.toml",
                }
                require((name.endswith(".rs") or manifest) and not path.is_absolute()
                        and ".." not in path.parts and name not in affected,
                        "Invalid source path in the baseline observer patch")
                affected.add(name)
            if repair_hash is not None and sha256(patch).hexdigest() == repair_hash:
                require(affected == CANCELLATION_REPAIR_FILES,
                        "The reference cancellation repair must preserve the ingress timing and configuration files")
            paths.update(affected)
        uses_ingress = scope in INGRESS_WORKLOADS
        preimages = paths | INGRESS_PREIMAGES if uses_ingress else paths
        original = {}
        with subprocess.Popen(["git", "--no-replace-objects", "archive", "--format=tar", commit], cwd=ROOT,
                              stdout=subprocess.PIPE) as process:
            with tarfile.open(fileobj=process.stdout, mode="r|") as archive:
                for member in archive:
                    name = member.name
                    if not source_input(name, FROZEN_ABI_HEADER):
                        continue
                    require(member.isfile() and name not in original, f"Invalid baseline Rust input: {name}")
                    with archive.extractfile(member) as stream:
                        if name in preimages:
                            output = source / name
                            output.parent.mkdir(parents=True, exist_ok=True)
                            output.write_bytes(stream.read())
                            original[name] = digest(output)
                        else:
                            original[name] = file_digest(stream, "sha256").hexdigest()
            require(process.wait(timeout=60) == 0 and "Cargo.lock" in original,
                    "Could not read the approved Git input tree")
        if uses_ingress:
            paths.update(apply(source)["after_sha256"])
        for patch in patches:
            subprocess.run(["git", "apply", "-"], input=patch, cwd=source, check=True, timeout=15)
        before = {name: original[name] for name in paths & original.keys()}
        after = {name: digest(source / name) for name in paths}
    return commit, original, before, after


def stage_baseline(checkout, registry, scope, *, cancellation_repair=False):
    """Materialize exactly the approved Git input and replay only its observer patch."""
    commit, inputs, before, after = baseline_sources(registry, scope, cancellation_repair=cancellation_repair)
    checkout.mkdir()
    with subprocess.Popen(
        ["git", "--no-replace-objects", "archive", "--format=tar", commit], cwd=ROOT, stdout=subprocess.PIPE,
    ) as process:
        with tarfile.open(fileobj=process.stdout, mode="r|") as archive:
            archive.extractall(checkout, filter="data")
        require(process.wait(timeout=60) == 0, "Could not restore the approved performance baseline")
    require(all(digest(checkout / name) == value for name, value in inputs.items()),
            "The materialized performance baseline differs from its approved Git tree")
    if scope in INGRESS_WORKLOADS:
        apply(checkout)
    for patch in observer_patches(registry, scope, cancellation_repair=cancellation_repair):
        subprocess.run(["git", "apply", "-"], input=patch, cwd=checkout,
                       env={**os.environ, "GIT_CEILING_DIRECTORIES": str(checkout.parent)},
                       check=True, timeout=30)
    prepared = {**inputs, **after}
    require(all(digest(checkout / name) == value for name, value in prepared.items()),
            "The actual baseline observer overlay differs from the approved patch")
    return {"baseline_commit": commit}, inputs, prepared, before, after


def main():
    """Verify the selected Git reference in the temporary measurement checkout."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("checkout", type=Path)
    args = parser.parse_args()
    try:
        measured = args.checkout.resolve(strict=True)
        require(measured != ROOT and not args.checkout.is_symlink(),
                "Use an explicitly supplied temporary Git checkout for the observer")
        registry = current_recipe(frozen_workloads(TOOLS_REVISION, TOOL_WORKLOAD_BLOB))
        expected = approved_baseline(registry)
        require(git(measured, "rev-parse", "HEAD").decode().strip() == expected
                and not git(measured, "status", "--porcelain"), "The measurement checkout differs from the selected Git input")
        receipt = apply(measured)
        print(json.dumps({"role": "baseline", "commit": expected, **receipt}))
    except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Ingress observer staging failed: {error}\n")


if __name__ == "__main__":
    main()
