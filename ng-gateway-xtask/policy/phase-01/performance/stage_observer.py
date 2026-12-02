#!/usr/bin/env python3.13
"""Place the registered performance observers in the approved Git baseline."""

import argparse
from hashlib import file_digest
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory

POLICY = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(POLICY))
from check import ROOT, digest, require, unique_object
from performance.paired_receipt import approved_baseline, inside, source_input

INGRESS_PREIMAGES = {
    "ng-gateway-core/src/lib.rs",
    "ng-gateway-core/Cargo.toml",
    "ng-gateway-core/src/southward/ingress/collection.rs",
    "ng-gateway-bin/Cargo.toml",
    "ng-gateway-bin/src/main.rs",
}
INGRESS_WORKLOADS = {"zero_rules", "fan_out", "websocket", "snapshot", "native_abi", "sparse_dirty", "fixed_dirty"}
ZERO_RULE_REPAIR_FILES = {"ng-gateway-core/src/collector.rs", "ng-gateway-sdk/src/collection.rs"}


def git(checkout, *args):
    """Run Git against just the named repository or measurement checkout."""
    return subprocess.check_output(["git", *args], cwd=checkout, timeout=90)


def replace(source, old, new):
    """Place a probe at a unique real source statement."""
    require(source.count(old) == 1, f"Measurement anchor is missing or ambiguous: {old.strip()}")
    return source.replace(old, new, 1)


def function(source, start, next_item, edit):
    """Constrain a placement to the measured function body."""
    index = source.index(start)
    last = source.index(next_item, index)
    return source[:index] + edit(source[index:last]) + source[last:]


def collection(source):
    """Observe validation through publication and store the sample after guards retire."""
    source = replace(source, "        let runtime = self.runtime()?;", """        #[cfg(feature = "phase01-observation")]
        let ingress_started = crate::performance_observer::IngressStart::now();
        let runtime = self.runtime()?;""")
    source = replace(source, "        if outcome.identity() != context.identity()",
                     """        #[cfg(feature = "phase01-observation")]
        let mut ingress_counts = crate::performance_observer::IngressCounts::default();
        if outcome.identity() != context.identity()""")
    source = replace(source, ".all(|(actual, expected)| actual.point_id == expected.point_id)",
                     """.all(|(actual, expected)| {
                    #[cfg(feature = "phase01-observation")]
                    { ingress_counts.checks += 1; }
                    actual.point_id == expected.point_id
                })""")
    visits = "        for (coverage, point) in outcome.coverage().iter().zip(context.expected()) {"
    source = replace(source, visits, visits + """
            #[cfg(feature = "phase01-observation")]
            { ingress_counts.dispositions += 1; }""")
    source = replace(source, "        self.commit_batches(&runtime, batches, None)?;",
                     """        self.commit_batches(&runtime, batches, None)?;
        #[cfg(feature = "phase01-observation")]
        let ingress_published = ingress_started.published(ingress_counts);""")
    return replace(source, "        self.bus.notify();", """        self.bus.notify();
        #[cfg(feature = "phase01-observation")]
        {
            drop(session);
            crate::performance_observer::record(ingress_published, observations, failed_points);
        }""")


def host(source):
    """Flush only after the Gateway's ordinary shutdown has succeeded."""
    source = replace(source, "    owner.runtime().block_on(async {", "    let outcome = owner.runtime().block_on(async {")
    return replace(source, "\n    })", """
    });
    drop(owner);
    #[cfg(feature = "phase01-observation")]
    if outcome.is_ok() {
        ng_gateway_core::performance_observer::write_samples().map_err(|cause| NGError::StdError(Box::new(cause)))?;
    }
    outcome""")


def allocator(source):
    """Copy the current observer wrapper while delegating to each original platform allocator."""
    current = (ROOT / "ng-gateway-bin/src/main.rs").read_text()
    first = current.index('#[cfg(all(target_os = "linux", not(feature = "phase01-observation")))]')
    last = current.index("\nuse clap::Parser;", first)
    return replace(source, '''#[cfg(target_os = "linux")]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;''', current[first:last].rstrip())


def apply(destination):
    """Bind the direct main-workspace probe to the original baseline boundaries."""
    observer = "ng-gateway-core/src/performance_observer.rs"
    fragment = ROOT / observer
    trace = destination / observer
    lib = destination / "ng-gateway-core/src/lib.rs"
    core_manifest = destination / "ng-gateway-core/Cargo.toml"
    bin_manifest = destination / "ng-gateway-bin/Cargo.toml"
    ingress = destination / "ng-gateway-core/src/southward/ingress/collection.rs"
    bin_main = destination / "ng-gateway-bin/src/main.rs"
    changes = {
        lib: replace(lib.read_text(), "pub mod observer;\n",
                     'pub mod observer;\n#[cfg(feature = "phase01-observation")]\npub mod performance_observer;\n'),
        core_manifest: replace(core_manifest.read_text(), "\n# Local\n",
                               "\n[features]\nphase01-observation = []\n\n# Local\n"),
        bin_manifest: replace(bin_manifest.read_text(), "[features]\n",
                              '[features]\nphase01-observation = ["ng-gateway-core/phase01-observation"]\n'),
        ingress: function(ingress.read_text(), "    fn finish_collection(", "    fn fail_collection(", collection),
        bin_main: allocator(function(bin_main.read_text(), "fn main() -> NGResult<()> {", "\n}\n", host)),
    }
    original = {path.relative_to(destination).as_posix(): digest(path) for path in changes}
    with trace.open("xb") as stream:
        stream.write(fragment.read_bytes())
    for path, contents in changes.items():
        path.write_text(contents)
    return {"observer_sha256": digest(trace), "before_sha256": original,
            "after_sha256": {path.relative_to(destination).as_posix(): digest(path) for path in (*changes, trace)}}


def zero_rule_repair_patch(registry):
    """Resolve the two-file cancellation repair for the affected zero-rule scale."""
    repair = registry["baseline_reference"]["zero_rules_cancellation_repair"]
    require(set(repair) == {"points", "patch", "sha256"} and repair["points"] == [100_000],
            "The P00 cancellation repair may only be used at 100,000 zero-rule points")
    patch = inside(repair["patch"])
    require(patch.is_file() and digest(patch) == repair["sha256"],
            "The recorded P00 cancellation repair changed")
    return patch


def observer_patches(registry, scope, *, cancellation_repair=False):
    """Snapshot readers use the same original WebSocket placement and their own owner observation."""
    sources = registry["baseline_reference"]["observer_sources"]
    if scope == "zero_rules":
        require(sources[scope] == "ng-gateway-core/src/performance_observer.rs",
                "Zero-rule comparison must use the registered common ingress observer")
        return [zero_rule_repair_patch(registry)] if cancellation_repair else []
    require(not cancellation_repair, "Only the affected zero-rule scale qualified the cancellation repair")
    scopes = ("websocket", "snapshot") if scope == "snapshot" else (scope,)
    return [inside(sources[name]) for name in scopes]


def baseline_sources(registry, scope, *, cancellation_repair=False):
    """Recreate the approved observer postimage from the pinned Git tree."""
    commit = approved_baseline(registry)
    resolved = subprocess.check_output(["git", "rev-parse", "--verify", f"{commit}^{{commit}}"],
                                       cwd=ROOT, text=True, timeout=15).strip()
    require(resolved == commit, "The workload needs the immutable approved baseline commit")
    patches = observer_patches(registry, scope, cancellation_repair=cancellation_repair)
    with TemporaryDirectory(prefix="p01-observer-input-") as temporary:
        source = Path(temporary)
        paths = set()
        for patch in patches:
            changes = subprocess.check_output(["git", "apply", "--numstat", "-z", str(patch)],
                                              cwd=source, timeout=15)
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
            if cancellation_repair:
                require(affected == ZERO_RULE_REPAIR_FILES,
                        "The P00 cancellation repair must preserve the ingress timing and configuration files")
            paths.update(affected)
        uses_ingress = scope in INGRESS_WORKLOADS
        preimages = paths | INGRESS_PREIMAGES if uses_ingress else paths
        original = {}
        with subprocess.Popen(["git", "archive", "--format=tar", commit], cwd=ROOT,
                              stdout=subprocess.PIPE) as process:
            with tarfile.open(fileobj=process.stdout, mode="r|") as archive:
                for member in archive:
                    name = member.name
                    if not source_input(name):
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
            subprocess.run(["git", "apply", str(patch)], cwd=source, check=True, timeout=15)
        before = {name: original[name] for name in paths & original.keys()}
        after = {name: digest(source / name) for name in paths}
    return commit, original, before, after


def stage_baseline(checkout, registry, scope, *, cancellation_repair=False):
    """Materialize exactly the approved Git input and replay only its observer patch."""
    commit, inputs, before, after = baseline_sources(registry, scope, cancellation_repair=cancellation_repair)
    checkout.mkdir()
    with subprocess.Popen(
        ["git", "archive", "--format=tar", commit], cwd=ROOT, stdout=subprocess.PIPE,
    ) as process:
        with tarfile.open(fileobj=process.stdout, mode="r|") as archive:
            archive.extractall(checkout, filter="data")
        require(process.wait(timeout=60) == 0, "Could not restore the approved performance baseline")
    require(all(digest(checkout / name) == value for name, value in inputs.items()),
            "The materialized performance baseline differs from its approved Git tree")
    if scope in INGRESS_WORKLOADS:
        apply(checkout)
    for patch in observer_patches(registry, scope, cancellation_repair=cancellation_repair):
        subprocess.run(["git", "apply", str(patch)], cwd=checkout,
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
        reference = json.loads((POLICY / "performance-workloads.json").read_bytes(),
                               object_pairs_hook=unique_object)["baseline_reference"]
        expected = reference["gateway_commit"]
        require(git(measured, "rev-parse", "HEAD").decode().strip() == expected
                and not git(measured, "status", "--porcelain"), "The measurement checkout differs from the selected Git input")
        receipt = apply(measured)
        print(json.dumps({"role": "baseline", "commit": expected, **receipt}))
    except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Ingress observer staging failed: {error}\n")


if __name__ == "__main__":
    main()
