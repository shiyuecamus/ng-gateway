#!/usr/bin/env python3
"""Require an accepted RS006 invocation for every newly compiled first-party Cargo artifact."""

import argparse
from collections import defaultdict
from functools import lru_cache
from hashlib import file_digest, sha256
import json
import os
import sys
from pathlib import Path
import tomllib

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

ROOT = Path(__file__).resolve().parents[3]


def digest(path):
    with path.open("rb") as stream:
        return file_digest(stream, "sha256").hexdigest()


def absolute(path):
    path = Path(path)
    if not path.is_absolute():
        raise ValueError(f"Expected an absolute Cargo path: {path}")
    return path.resolve(strict=True)


def package_directory(event, workspace):
    manifest = Path(event["manifest_path"])
    if not manifest.is_absolute() or not manifest.is_relative_to(workspace):
        return None
    directory = manifest.parent.relative_to(workspace)
    return None if directory.parts and directory.parts[0] == "third-party" else directory


def labels(event, directory):
    target = event["target"]
    return (directory, target["name"].replace("-", "_"), event["profile"]["test"])


def profile_boolean(value, default):
    if value is None:
        return default
    if value in ("yes", "on", "true", "1", "y"):
        return True
    if value in ("no", "off", "false", "0", "n"):
        return False
    raise ValueError(f"Unsupported compiler profile boolean: {value}")


def debug_info(value):
    equivalent = {None: "0", "none": "0", "limited": "1", "full": "2"}
    return equivalent.get(value, str(value))


def compiler_profile(receipt):
    actual = receipt["profile"]
    opt = actual["opt_level"] or "0"
    assertions = profile_boolean(actual["debug_assertions"], opt == "0")
    overflow = profile_boolean(actual["overflow_checks"], assertions)
    return {"opt_level": opt, "debuginfo": debug_info(actual["debuginfo"]),
            "debug_assertions": assertions, "overflow_checks": overflow, "test": receipt["test"]}


def features(cfg):
    return sorted({json.loads(arg.removeprefix("feature=")) for arg in cfg if arg.startswith("feature=")})


def output_context(path, target_dir, targets, profiles):
    """Use Cargo's target/profile layout rather than artifact names to identify a compilation context."""
    parts = path.relative_to(target_dir).parts
    if parts and parts[0] in targets:
        target, profile = parts[:2]
    else:
        target, profile = None, parts[0]
    if profile not in profiles:
        raise ValueError(f"Unsupported Cargo target/profile output layout: {path}")
    return target, profile


@lru_cache
def package_name(manifest):
    return tomllib.loads(manifest.read_text())["package"]["name"]


def manifest_harnessless_binary(manifest, target, source):
    """Return the declared Cargo bench/test role that provides its own entry point."""
    kinds = target["kind"]
    if kinds not in (["bench"], ["test"]) or target["crate_types"] != ["bin"]:
        return False
    targets = tomllib.loads(manifest.read_text()).get(kinds[0], ())
    named = [row for row in targets if row.get("name") == target["name"]]
    if len(named) != 1 or named[0].get("harness") is not False:
        return False
    declared_source = named[0].get("path")
    return declared_source is None or (manifest.parent / declared_source).resolve() == source


def receipt_pool(receipt_dir, registry, raw_digests=None):
    records = defaultdict(list)
    for path in sorted(receipt_dir.glob("rustc-*.json")):
        raw = path.read_bytes()
        receipt = json.loads(raw)
        if raw_digests is not None:
            raw_digests[path] = sha256(raw).hexdigest()
        if (receipt["schema_version"] != 2 or receipt["suite"] != "foundation"
                or receipt["lint_registry_sha256"] != registry):
            raise ValueError(f"Compiler receipt provenance is invalid in {path}")
        if receipt["findings"] or receipt["suppressions"] or receipt["clippy_suppressions"]:
            raise ValueError(f"Compiler receipt contains a prohibited lint setting in {path}")
        if (type(receipt["test"]) is not bool or type(receipt["test_harness"]) is not bool
                or receipt["test"] != (receipt["test_harness"] or "test" in receipt["cfg"])):
            raise ValueError(f"Compiler receipt test role disagrees with its harness and cfg in {path}")
        key = (Path(receipt["package_directory"]), receipt["crate_name"], receipt["test"])
        records[key].append((path, receipt))
    return records


def matching_context(event, receipt, compiler, builds):
    target = event["target"]
    manifest = absolute(event["manifest_path"])
    source = absolute(target["src_path"])
    tool = absolute(receipt["compiler"])
    if (not receipt["completed"] or tool.stem != compiler or str(tool) != receipt["compiler"]
            or receipt["package"] != package_name(manifest)
            or receipt["package_version"] != event["package_id"].rsplit("#", 1)[-1].rsplit("@", 1)[-1]
            or receipt["crate_root"] != str(source) or receipt["crate_root_sha256"] != digest(source)
            or receipt["edition"] != target["edition"]):
        return False
    actual_profile = compiler_profile(receipt)
    expected = {**event["profile"], "debuginfo": debug_info(event["profile"]["debuginfo"])}
    if actual_profile != expected or features(receipt["cfg"]) != sorted(event["features"]):
        return False
    # Cargo's test role includes both rustc harnesses and explicit custom entry points.
    if receipt["test"]:
        harnessless = manifest_harnessless_binary(manifest, target, source)
        if receipt["test_harness"] == harnessless or receipt["crate_types"] not in ([], ["bin"]):
            return False
    elif sorted(receipt["crate_types"]) != sorted(target["crate_types"]):
        return False
    build_out = receipt["build_script_out_dir"]
    candidates = builds.get(event["package_id"], {})
    if target["kind"] == ["custom-build"] or not candidates:
        return build_out is None
    if build_out is None:
        return False
    script_cfg = candidates.get(absolute(build_out))
    return script_cfg is not None and script_cfg.issubset(receipt["cfg"])


def copied_publication(event, receipt, published, emitted, out_dir, emit):
    """Bind the pinned Cargo's copied link outputs by role, exact paths and bytes."""
    if emit != "link":
        return False
    target = event["target"]
    crate = receipt["crate_name"]
    extra = receipt["extra_filename"] or ""
    if target["kind"] == ["custom-build"]:
        expected = (not receipt["test_harness"] and bool(extra)
                    and out_dir.parent.name == "build" and published.parent == out_dir
                    and published.name == target["name"] == "build-script-build"
                    and emitted.name == crate + extra)
    elif out_dir.name != "deps" or published.parent != out_dir.parent or receipt["test_harness"]:
        return False
    elif target["kind"] == ["bin"]:
        expected = published.name == target["name"] and emitted.name == crate + extra
    else:
        extensions = {"rlib": (".rlib",), "lib": (".rlib",), "staticlib": (".a",),
                      "cdylib": (".dylib", ".so"), "dylib": (".dylib", ".so")}
        permitted = {suffix for kind in target["crate_types"] for suffix in extensions.get(kind, ())}
        suffix = published.suffix
        expected = (suffix in permitted and published.name == f"lib{crate}{suffix}"
                    and emitted.name == f"lib{crate}{extra}{suffix}")
    return expected and published.is_file() and digest(published) == digest(emitted)


def matches_output(event, receipt, files, target_dir, targets, profiles):
    out_dir = absolute(receipt["out_dir"])
    context = output_context(out_dir, target_dir, targets, profiles)
    if receipt["target"] != context[0] or any(output_context(path, target_dir, targets, profiles) != context
                                             for path in files):
        return False
    outputs = []
    for item in receipt["artifacts"]:
        path = absolute(item["artifact"])
        if path.parent != out_dir or item["emit"] not in ("link", "metadata") or not path.is_file():
            raise ValueError(f"Invalid artifact notification in compiler output: {path}")
        outputs.append((path, item["emit"]))
    return bool(files) and all(
        any(path == emitted or path.samefile(emitted)
            or copied_publication(event, receipt, path, emitted, out_dir, emit)
            for emitted, emit in outputs)
        for path in files)


def file_ref(path, content_digest=None):
    """Name the actual bytes used by a selected proof."""
    path = path.resolve(strict=True)
    return {"path": str(path), "sha256": content_digest or digest(path)}


def unique_fields(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"Duplicate match receipt field: {key}")
        result[key] = value
    return result


def match_receipt(path, report, replay):
    """Publish to a new path or compare an existing receipt to the raw matcher output."""
    if replay:
        saved = json.loads(path.read_bytes(), object_pairs_hook=unique_fields)
        if json.dumps(saved, sort_keys=True) != json.dumps(report, sort_keys=True):
            raise ValueError("Saved RS006 match receipt differs from the actual matcher output")
    else:
        with path.open("x", encoding="utf-8") as stream:
            json.dump(report, stream, indent=2, ensure_ascii=False)
            stream.write("\n")


def verify(events_path, receipt_dir, registry_path, compiler, *, workspace=ROOT,
           target_dir=None, targets=(), profiles=("debug", "release"),
           emit_match_receipt=None, verify_match_receipt=None):
    """Require one distinct real compiler output proof for every Cargo artifact step."""
    if emit_match_receipt is not None and verify_match_receipt is not None:
        raise ValueError("Choose emission or verification of one match receipt")
    machine = emit_match_receipt is not None or verify_match_receipt is not None
    package_name.cache_clear()
    workspace = workspace.resolve(strict=True)
    target_dir = (target_dir or Path(os.environ.get("CARGO_TARGET_DIR", workspace / "target"))).resolve(strict=True)
    raw_events = events_path.read_bytes()
    lines = raw_events.splitlines()
    events = [json.loads(line) for line in lines]
    if (not events or events[-1] != {"reason": "build-finished", "success": True}
            or sum(event["reason"] == "build-finished" for event in events) != 1):
        raise ValueError("Cargo did not record a unique successful terminal build")

    builds = defaultdict(dict)
    for event in events:
        if event["reason"] == "build-script-executed":
            directory = Path(event["out_dir"]).resolve()
            package_builds = builds[event["package_id"]]
            cfg = frozenset(event["cfgs"])
            if directory in package_builds and package_builds[directory] != cfg:
                raise ValueError(f"Ambiguous build-script configuration: {directory}")
            package_builds[directory] = cfg

    registry = digest(registry_path)
    raw_receipts = {} if machine else None
    records = receipt_pool(receipt_dir, registry, raw_receipts)
    matched = set()
    fresh = 0
    units = []
    errors = []
    for index, event in enumerate(events):
        if event["reason"] != "compiler-artifact":
            continue
        directory = package_directory(event, workspace)
        if directory is None:
            continue
        if machine:
            unit = {"event_index": index, "event_sha256": sha256(lines[index]).hexdigest(), "cargo_unit": event}
            units.append(unit)
        if event["fresh"]:
            fresh += 1
            if machine:
                unit["status"] = "fresh_without_current_invocation"
            continue
        key = labels(event, directory)
        files = [absolute(path) for path in event["filenames"]]
        matching = [
            (path, row) for path, row in records.get(key, ())
            if matching_context(event, row, compiler, builds)
            and matches_output(event, row, files, target_dir, targets, profiles)
        ]
        if len(matching) != 1 or matching[0][0] in matched:
            failure = f"Missing, ambiguous, or reused compiler receipt for {key}: {event['filenames']}"
            if not machine:
                raise ValueError(failure)
            errors.append(failure)
            cause = ("missing" if not matching else "ambiguous" if len(matching) != 1 else "reused")
            unit.update(status="uncovered", reason=cause,
                        candidate_receipts=[file_ref(path, raw_receipts[path]) for path, _ in matching])
            continue
        path, row = matching[0]
        matched.add(path)
        if machine:
            unit.update(status="matched", compiler_receipt=file_ref(path, raw_receipts[path]),
                        compiler=file_ref(Path(row["compiler"])),
                        authored_root=file_ref(Path(row["crate_root"]), row["crate_root_sha256"]),
                        explicit_target=row["target"], cfg=row["cfg"], test_harness=row["test_harness"],
                        compiler_out_dir=row["out_dir"], cargo_outputs=[file_ref(file) for file in files],
                        compiler_outputs=[{"emit": item["emit"], **file_ref(Path(item["artifact"]))}
                                          for item in row["artifacts"]])
    if not matched:
        errors.append("Cargo did not compile any first-party artifacts in this invocation")
    unused = [path for group in records.values() for path, _ in group if path not in matched]
    if unused:
        errors.append(f"Compiler receipt has no newly compiled Cargo unit: {unused[0]}")

    if machine:
        events_digest = sha256(raw_events).hexdigest()
        if (digest(events_path) != events_digest or digest(registry_path) != registry
                or any(digest(path) != value for path, value in raw_receipts.items())
                or set(receipt_dir.glob("rustc-*.json")) != raw_receipts.keys()):
            raise ValueError("RS006 raw matcher inputs changed while recording")
        report = {
            "schema_version": 1,
            "suite": "foundation",
            "rule_id": "RS006",
            "scope": "selected_first_party_cargo_invocation",
            "state": "incomplete_match" if errors else "matched_observed_new_units",
            "inputs": {"cargo_events": file_ref(events_path, events_digest), "lint_registry": file_ref(registry_path, registry),
                       "receipt_dir": str(receipt_dir.resolve(strict=True)), "workspace": str(workspace), "target_dir": str(target_dir),
                       "compiler": compiler, "explicit_target_dirs": list(targets), "profile_dirs": list(profiles)},
            "counts": {"matched": len(matched), "fresh_without_current_invocation": fresh,
                       "uncovered": sum(unit["status"] == "uncovered" for unit in units),
                       "unused_receipts": len(unused)},
            "units": units,
            "unused_receipts": [file_ref(path, raw_receipts[path]) for path in unused],
            "required_additional_coverage": ["canonical_command_source_identity", "complete_cargo_unit_and_cfg_inventory"],
        }
        path = verify_match_receipt if verify_match_receipt is not None else emit_match_receipt
        match_receipt(path, report, verify_match_receipt is not None)
    if errors:
        raise ValueError(errors[0])
    print(f"RS006 matched {len(matched)} newly compiled Cargo units to {compiler} receipts"
          f" ({fresh} fresh first-party units without a current invocation)")


def main():
    """Fail the workflow when compiler coverage or its input identity is incomplete."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cargo_events", type=Path)
    parser.add_argument("receipts", type=Path)
    parser.add_argument("lint_registry", type=Path)
    parser.add_argument("compiler", choices=("rustc", "clippy-driver"))
    parser.add_argument("--workspace", type=Path, default=ROOT)
    parser.add_argument("--target-dir", type=Path)
    parser.add_argument("--target", action="append", default=[])
    parser.add_argument("--profile-dir", action="append", default=[])
    output = parser.add_mutually_exclusive_group()
    output.add_argument("--emit-match-receipt", type=Path, help="Write a new selected-unit receipt")
    output.add_argument("--verify-match-receipt", type=Path, help="Replay the same raw match and compare its receipt")
    args = parser.parse_args()
    try:
        verify(args.cargo_events, args.receipts, args.lint_registry, args.compiler, workspace=args.workspace,
               target_dir=args.target_dir, targets=args.target, profiles=args.profile_dir or ("debug", "release"),
               emit_match_receipt=args.emit_match_receipt, verify_match_receipt=args.verify_match_receipt)
    except (KeyError, OSError, TypeError, ValueError) as error:
        parser.exit(1, f"RS006 compiler evidence failed: {error}\n")


if __name__ == "__main__":
    main()
