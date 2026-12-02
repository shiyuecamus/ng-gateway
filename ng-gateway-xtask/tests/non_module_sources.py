#!/usr/bin/env python3.13
"""Validate referenced non-module inputs and the required fail-closed outcomes."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "policy" / "phase-01"))
from identity_template_proof import digest
from non_module_sources import (CONTRACT_REPLAY, CONTRACT_WORKER, IDENTITY, TEMPLATE,
                                identity, opcua_fixtures)
from performance.stage_observer import apply as stage_observer

ROOT = Path.cwd().resolve()
OBSERVER = "ng-gateway-core/src/performance_observer.rs"
COLLECTION = "ng-gateway-core/src/southward/ingress/collection.rs"
OBSERVER_INPUTS = (COLLECTION, "ng-gateway-core/Cargo.toml", "ng-gateway-core/src/lib.rs",
                   "ng-gateway-bin/Cargo.toml", "ng-gateway-bin/src/main.rs")


class BaselineObserver(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        contract = ROOT / "ng-gateway-xtask/policy/phase-01/performance-workloads.json"
        commit = json.loads(contract.read_bytes())["baseline_reference"]["gateway_commit"]
        for name in OBSERVER_INPUTS:
            target = self.root / name
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(subprocess.check_output(["git", "show", f"{commit}:{name}"], cwd=ROOT, timeout=15))

    def test_baseline_compiles_the_direct_main_observer(self):
        staged = stage_observer(self.root)
        self.assertEqual(staged["observer_sha256"], digest((ROOT / OBSERVER).read_bytes()))
        self.assertEqual((self.root / OBSERVER).read_bytes(), (ROOT / OBSERVER).read_bytes())
        self.assertEqual(set(staged["before_sha256"]), set(OBSERVER_INPUTS))
        self.assertEqual(set(staged["after_sha256"]), {*OBSERVER_INPUTS, OBSERVER})
        bin_manifest = "ng-gateway-bin/Cargo.toml"
        self.assertEqual(tomllib.loads((self.root / bin_manifest).read_text())["features"]["phase01-observation"],
                         tomllib.loads((ROOT / bin_manifest).read_text())["features"]["phase01-observation"])
        core_manifest = "ng-gateway-core/Cargo.toml"
        baseline = tomllib.loads((self.root / core_manifest).read_text())
        current = tomllib.loads((ROOT / core_manifest).read_text())
        self.assertEqual(baseline["features"]["phase01-observation"], [])
        self.assertEqual(current["features"]["phase01-observation"], ["ng-gateway-native/phase01-observation"])

    def test_ambiguous_publication_placement_leaves_the_baseline_unmodified(self):
        source = self.root / COLLECTION
        original = source.read_text()
        anchor = "        self.commit_batches(&runtime, batches, None)?;"
        self.assertIn(anchor, original)
        source.write_text(original.replace(anchor, f"{anchor}\n{anchor}", 1))
        before = {name: digest((self.root / name).read_bytes()) for name in OBSERVER_INPUTS}
        with self.assertRaisesRegex(ValueError, "anchor is missing or ambiguous"):
            stage_observer(self.root)
        self.assertFalse((self.root / OBSERVER).exists())
        self.assertEqual({name: digest((self.root / name).read_bytes()) for name in OBSERVER_INPUTS}, before)

    def test_staging_preserves_an_existing_observer(self):
        probe = self.root / OBSERVER
        probe.write_bytes(b"existing probe")
        before = {name: digest((self.root / name).read_bytes()) for name in OBSERVER_INPUTS}
        with self.assertRaises(FileExistsError):
            stage_observer(self.root)
        self.assertEqual(probe.read_bytes(), b"existing probe")
        self.assertEqual({name: digest((self.root / name).read_bytes()) for name in OBSERVER_INPUTS}, before)


class NonModuleSources(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        for input_path in (IDENTITY, TEMPLATE):
            staged = self.root / input_path
            staged.parent.mkdir(parents=True, exist_ok=True)
            staged.write_bytes((ROOT / input_path).read_bytes())

    def edit(self, input_path, original, replacement):
        staged = self.root / input_path
        before = staged.read_text()
        self.assertIn(original, before)
        staged.write_text(before.replace(original, replacement, 1))

    def test_template_wiring_cannot_accept_without_compilation(self):
        result = identity(self.root)
        self.assertEqual(result["state"], "deferred")
        self.assertIn("Awaiting the current Native identity test", result["detail"])
        self.edit(IDENTITY, 'include_str!("identity/native_plugin_identity.rs")', 'include_str!("other.rs")')
        result = identity(self.root)
        self.assertEqual(result["state"], "deferred")
        self.assertIn("Awaiting the current Native identity test", result["detail"])


    def test_empty_native_catalogue_never_confirms_the_template(self):
        target = self.root / "target"
        target.mkdir()
        catalogue = target / "native-tests.json"
        catalogue.write_text('{"schema_version":1,"cases":[]}')
        with patch.dict(os.environ, {"CARGO_TARGET_DIR": str(target)}):
            result = identity(self.root, catalogue)
        self.assertEqual(result["state"], "deferred")
        self.assertIn("Missing the exact current identity test terminal", result["detail"])


class OpcuaStandaloneSources(unittest.TestCase):
    def test_registered_sources_wait_for_actual_compiler_outputs(self):
        results = opcua_fixtures(ROOT)
        self.assertEqual(len(results), 2)
        self.assertTrue(all(row["state"] == "deferred" for row in results), results)
        self.assertTrue(all(set(row["inputs_sha256"]) == {row["source"], CONTRACT_WORKER, CONTRACT_REPLAY}
                            and "current Contracts rustc results" in row["detail"] for row in results))

    def test_older_or_foreign_compiler_outputs_cannot_confirm_sources(self):
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory).resolve()
            build = work / "build-receipt.json"
            build.write_text(json.dumps({"root": str(ROOT), "profile": "release", "target": str(ROOT / "target")}))
            (work / "contracts").mkdir()
            results = opcua_fixtures(ROOT, work, build)
            self.assertEqual(len(results), 2)
            self.assertTrue(all(row["state"] == "deferred" and "outside the current Release" in row["detail"]
                                for row in results), results)


if __name__ == "__main__":
    unittest.main()
