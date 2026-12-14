#!/usr/bin/env python3.13
"""Validate referenced non-module inputs and the required fail-closed outcomes."""

from hashlib import sha256
from http.server import BaseHTTPRequestHandler, HTTPServer
from threading import Thread
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "verification"))
from system.identity_template_proof import digest
from architecture.non_module_sources import (CONTRACT_REPLAY, CONTRACT_WORKER, IDENTITY, TEMPLATE,
                                identity, opcua_fixtures)
from performance import observe_dirty, observe_zero_rules
from performance.paired_receipt import FROZEN_OBSERVATION_FEATURE
from performance.frozen_observations import frozen_runner_paths, frozen_sampling_contract, verify_sampling_sources
from performance.stage_observer import (
    PRODUCT_REVISION, TOOLS_REVISION, TOOL_WORKLOAD_BLOB, apply as stage_observer,
    frozen_workloads, git as history_git, observer_patches,
)

ROOT = Path.cwd().resolve()
OBSERVER = "ng-gateway-core/src/performance_observer.rs"
COLLECTION = "ng-gateway-core/src/southward/ingress/collection.rs"
OBSERVER_INPUTS = (COLLECTION, "ng-gateway-core/Cargo.toml", "ng-gateway-core/src/lib.rs",
                   "ng-gateway-bin/Cargo.toml", "ng-gateway-bin/src/main.rs")


class DeliveryInputs(unittest.TestCase):
    def test_machine_selection_never_skips_or_substitutes_a_systemd_case(self):
        from system import verify_lifecycle as lifecycle

        with tempfile.TemporaryDirectory() as raw:
            directory = Path(raw)
            host, validator = directory / "host", directory / "validator"
            host.write_bytes(b"ordinary gateway")
            validator.write_bytes(b"validation executable")
            with patch.object(lifecycle.sys, "platform", "darwin"):
                with self.assertRaisesRegex(ValueError, "Linux user manager"):
                    lifecycle.service_manager(directory, host, validator, None)
                for name in ["", "-m", ".", "guest/other", "one two"]:
                    with self.assertRaisesRegex(ValueError, "named local"):
                        lifecycle.guest_release(directory, name)

            def terminal(command, _log, *, timeout):
                case = command[command.index("--case") + 1]
                result = {"case": case, "manager": "systemd", "host_sha256": lifecycle.digest(host),
                          "unit_sha256": lifecycle.digest(lifecycle.SYSTEMD_UNIT), "validator_sha256": lifecycle.digest(validator)}
                result["database_inode"] = 1
                if case.endswith("-deadline"):
                    result.update(seconds=90, deadline={"TimeoutStartUSec": "1min 30s", "TimeoutStopUSec": "1min 30s",
                                                       "WatchdogUSec": "30s", "Result": "timeout", "ExecMainStatus": "9"})
                else:
                    result.update(first={"WatchdogTimestampMonotonic": "10"},
                                  subsequent_pulse={"WatchdogTimestampMonotonic": "11"},
                                  restarted={"ActiveState": "active", "NRestarts": "1"},
                                  interruption="SIGSTOP" if case == "watchdog" else "SIGKILL",
                                  watchdog_failure={"Result": "watchdog"} if case == "watchdog" else None,
                                  exit_receipt={"outcome": "clean"})
                if case == "shutdown-deadline":
                    result["host_sha256"] = "0" * 64
                Path(command[command.index("--output") + 1]).write_text(json.dumps(result))
                return 0, None
            with (patch.object(lifecycle, "guest_release", return_value=(["python3"], host, validator)),
                  patch.object(lifecycle, "run_recorded", side_effect=terminal) as execute):
                with self.assertRaisesRegex(ValueError, "Unbound systemd result for shutdown-deadline"):
                    lifecycle.service_manager(directory, host, validator, "guest")
                self.assertEqual(execute.call_count, 4)

    def test_loopback_readiness_rejects_redirects_and_ignores_inherited_proxies(self):
        from process_systemd import probe

        class ProbeHandler(BaseHTTPRequestHandler):
            def do_GET(self):
                if self.path == "/health/live":
                    self.send_response(302)
                    self.send_header("Location", "/health/ready")
                    self.end_headers()
                    return
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b"OK")

            def log_message(self, *args):
                return

        with HTTPServer(("127.0.0.1", 0), ProbeHandler) as server:
            worker = Thread(target=server.serve_forever, kwargs={"poll_interval": .02})
            worker.start()
            try:
                with patch.dict(os.environ, {"http_proxy": "http://127.0.0.1:1", "no_proxy": ""}, clear=True):
                    self.assertTrue(probe(server.server_port, "ready"))
                    self.assertFalse(probe(server.server_port, "live"))
            finally:
                server.shutdown()
                worker.join(timeout=3)
                self.assertFalse(worker.is_alive())


    def test_verification_is_deliverable_without_local_plans(self):
        from build_receipt import input_paths
        from catalogue import catalogue
        from architecture.capture_semantic import discover_scopes, make_request
        from architecture.native_test_cases import native_cases_by_owner

        paths = input_paths()
        self.assertFalse([str(p) for p in paths if not p.is_file() or p.suffix == ".md"])
        for suite, expected in {"foundation": 55, "lifecycle": 68, "collection": 57, "delivery": 52,
                                "contracts": 107, "schema": 9}.items():
            self.assertEqual(len(catalogue(suite)), expected)
        registry = ROOT / "ng-gateway-xtask/verification/architecture/semantic.toml"
        request, scopes, callees = make_request(discover_scopes(registry))
        self.assertEqual(len(scopes), 57)
        self.assertNotIn("ng-gateway-sdk/src/measurement.rs", {row["file"] for row in request["files"]})
        # Retain all historical obligations while allowing new branches in an existing owner.
        self.assertGreaterEqual(sum(len(row["queries"]) for row in request["files"]), 617)
        self.assertGreaterEqual(len(callees), 34)
        source = "ng-gateway-protocols/cjt188/src/record.rs"
        calls = next(row["queries"] for row in request["files"] if row["file"] == source)
        for name in ("quantity", "money"):
            expected = {i for i, query in enumerate(calls)
                        if query["kind"] == "resolve_call" and
                        (ROOT / source).read_bytes()[query["span"]["start"]:].startswith(f"Field::{name}(".encode())}
            self.assertTrue(expected)
            self.assertEqual(expected, {i for (file, i), (_, target) in callees.items()
                                        if file == source and target == f"record::Field::{name}"})
        native = native_cases_by_owner()
        self.assertEqual(len({(row["package"], row["target"], row["case"])
                              for tests in native.values() for row in tests}), 112)

    def test_system_verifiers_import_without_reference_observers(self):
        script = """
import sys
from pathlib import Path
from unittest.mock import patch
sys.path.insert(0, str(Path("ng-gateway-xtask/verification").resolve()))
original = Path.open
def without_history(path, *args, **kwargs):
    if "archive" in path.parts:
        raise FileNotFoundError(path.name)
    return original(path, *args, **kwargs)
with patch.object(Path, "open", without_history):
    from system import verify_foundation, verify_lifecycle, verify_peers
"""
        subprocess.run([sys.executable, "-B", "-c", script], cwd=ROOT, check=True, timeout=30)


class BaselineObserver(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        contract = ROOT / "ng-gateway-xtask/verification/performance/workloads.json"
        self.registry = json.loads(contract.read_bytes())
        commit = self.registry["baseline_reference"]["gateway_commit"]
        for name in OBSERVER_INPUTS:
            target = self.root / name
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(subprocess.check_output(["git", "show", f"{commit}:{name}"], cwd=ROOT, timeout=15))

    def test_baseline_reads_frozen_blobs_when_the_current_checkout_contains_another_observer(self):
        checkout = self.root / "candidate"
        subprocess.run(["git", "clone", "--quiet", "--shared", "--no-checkout", str(ROOT), str(checkout)],
                       check=True, timeout=30)
        repair = self.registry["baseline_reference"]["zero_rules_cancellation_repair"]
        for name in (OBSERVER, "ng-gateway-bin/src/main.rs", repair["patch"]):
            candidate = checkout / name
            candidate.parent.mkdir(parents=True, exist_ok=True)
            candidate.write_bytes(b"unrelated candidate instrumentation")
        with patch("performance.stage_observer.ROOT", checkout):
            staged = stage_observer(self.root)
            (original_patch,) = observer_patches(self.registry, "zero_rules", cancellation_repair=True)
        self.assertEqual(digest(original_patch), repair["sha256"])
        self.assertEqual(staged["observer_sha256"], "74862c08cad9b90763b0df26e0395fd96ee7aaa45a328346f6ddbfdc7783e449")
        self.assertEqual(digest((self.root / OBSERVER).read_bytes()), staged["observer_sha256"])
        self.assertEqual(set(staged["before_sha256"]), set(OBSERVER_INPUTS))
        self.assertEqual(set(staged["after_sha256"]), {*OBSERVER_INPUTS, OBSERVER})
        bin_manifest = "ng-gateway-bin/Cargo.toml"
        _, feature = FROZEN_OBSERVATION_FEATURE.split("/", 1)
        self.assertEqual(tomllib.loads((self.root / bin_manifest).read_text())["features"][feature],
                         [f"ng-gateway-core/{feature}"])
        core_manifest = "ng-gateway-core/Cargo.toml"
        baseline = tomllib.loads((self.root / core_manifest).read_text())
        self.assertEqual(baseline["features"][feature], [])

    def test_wrong_patch_selection_is_rejected_before_staging(self):
        sources = self.registry["baseline_reference"]["observer_sources"]
        sources["sparse_dirty"] = sources["mapped_json"]
        with self.assertRaisesRegex(ValueError, "historical baseline observer selection"):
            observer_patches(self.registry, "sparse_dirty")

    def test_different_frozen_observer_bytes_are_rejected_before_writing(self):
        def corrupted(checkout, *args):
            value = history_git(checkout, *args)
            return value + b"\n" if args[-1].endswith(":" + OBSERVER) else value

        with (patch("performance.stage_observer.git", side_effect=corrupted),
              self.assertRaisesRegex(ValueError, "measured preimage or postimage")):
            stage_observer(self.root)
        self.assertFalse((self.root / OBSERVER).exists())

    def test_historical_source_contract_rejects_another_release_or_recorded_manifest(self):
        self.assertEqual(frozen_sampling_contract(self.registry), PRODUCT_REVISION)
        self.registry["fixed_dirty_baseline_limits"]["frozen_candidate_commit"] = "0" * 40
        with self.assertRaisesRegex(ValueError, "frozen performance decision"):
            frozen_sampling_contract(self.registry)
        with self.assertRaisesRegex(ValueError, "sampling source identity"):
            verify_sampling_sources(PRODUCT_REVISION, "a" * 64, "b" * 64, {}, None)

    def test_historical_argv_paths_require_original_verified_runner_bytes(self):
        recorded = frozen_workloads(TOOLS_REVISION, TOOL_WORKLOAD_BLOB)
        repair = recorded["baseline_reference"]["zero_rules_cancellation_repair"]["patch"]
        directory = Path(repair).parent
        source = directory / "admit-workbooks.mjs"
        original = history_git(ROOT, "cat-file", "blob", f"{TOOLS_REVISION}:{source.as_posix()}")
        self.assertEqual(frozen_runner_paths({source.as_posix(): sha256(original).hexdigest()}, source.name),
                         {source.name: ROOT / source})
        with self.assertRaisesRegex(ValueError, "original admit-workbooks.mjs input changed"):
            frozen_runner_paths({source.as_posix(): sha256(original + b"\n").hexdigest()}, source.name)

    def test_active_candidate_cannot_borrow_an_archived_measurement_after_product_changes(self):
        for module, verify, key in (
            (observe_zero_rules, observe_zero_rules.verify_zero_rules, "retained_100000"),
            (observe_dirty, observe_dirty.verify_dirty_pairs, "retained_fixed"),
        ):
            with (self.subTest(scope=key), patch.object(module, "inside", return_value=self.root),
                  patch.object(module, "read_receipt", return_value={key: "prior"}),
                  patch.object(module, "verify_frozen_product", side_effect=ValueError("product changed")) as guard,
                  self.assertRaisesRegex(ValueError, "product changed")):
                verify(self.root / "receipt", self.registry, {})
            guard.assert_called_once_with(PRODUCT_REVISION)

    def test_current_fixed_changes_require_commit_and_peer_retention(self):
        def compare(baseline_acks, candidate_acks, *, points=1000, changed=100, current=True, host=10000):
            def sample(acks, committed):
                return {"accepted_points": committed, "confirmed_dirty_points": acks,
                        "state": "PASSED", "window_ns": 10**9,
                        "resources": {end: {"thermal_state": "nominal"} for end in ("start", "end")}}
            shape = {"scope": "fixed_dirty", "points": points, "changed": changed}
            pairs = [{"pair": i, "order": observe_dirty.execution_order(i),
                      "results": {"baseline": sample(base, 10000), "candidate": sample(candidate, host)}}
                     for i, (base, candidate) in enumerate(zip(baseline_acks, candidate_acks, strict=True), 1)]
            return observe_dirty.paired_scope(shape, pairs, self.registry, require_confirmed_rate=current)

        sdk = self.root / "ng-gateway-sdk"
        sdk.mkdir()
        manifest = sdk / "Cargo.toml"
        manifest.write_text('[package]\nversion = "0.3.0"\n')
        environment = patch.object(observe_dirty, "ROOT", self.root)
        environment.start()
        self.addCleanup(environment.stop)
        base = [10000] * 5
        for acks, verdict, accepted in ((9500, "target_met", True), (9436, "within_release_tolerance", True),
                                        (9000, "within_release_tolerance", True), (8999, "below_minimum", False)):
            with self.subTest(acks=acks):
                outcome = compare(base, [acks] * 5)
                self.assertEqual(outcome["mqtt_confirmation_policy"]["verdict"], verdict)
                self.assertEqual(outcome["complete"], accepted)
                self.assertEqual(outcome["confirmed_throughput_ratio"], acks / 10000)

        # The registered ratio of role medians is 90% in both cases.
        # Each paired rate still uses its own baseline, even when those baselines vary.
        varying = [9000, 9000, 10000, 11000, 11000]
        supported = compare(varying, [9000, 9000, 9000, 9000, 9000])
        self.assertEqual(supported["mqtt_confirmation_policy"]["pairs_at_minimum"], 3)
        self.assertTrue(supported["complete"])
        unsupported = compare(varying, [9000, 9000, 8999, 9000, 9000])
        self.assertEqual(unsupported["mqtt_confirmation_policy"]["pairs_at_minimum"], 2)
        self.assertEqual(unsupported["mqtt_confirmation_policy"]["verdict"], "insufficient_pair_support")
        self.assertFalse(unsupported["complete"])
        self.assertFalse(compare(base, [9500] * 5, host=9499)["complete"])
        self.assertFalse(compare(base, [9499] * 5, points=10000)["complete"])
        self.assertTrue(compare(base, [9500] * 5, points=10000)["complete"])
        self.assertFalse(compare(base, [9499] * 5, changed=1)["complete"])
        self.assertFalse(compare(base[:4], [9400] * 4)["complete"])
        self.assertFalse(compare([0] * 5, [0] * 5)["complete"])
        frozen = compare(base, [8900] * 5, current=False)
        self.assertTrue(frozen["complete"])
        self.assertNotIn("mqtt_confirmation_policy", frozen)

        for version in ("0.2.0", "0.4.0", "0.5.0"):
            with self.subTest(version=version):
                manifest.write_text(f'[package]\nversion = "{version}"\n')
                other = compare(base, [9499] * 5)
                self.assertEqual(other["mqtt_confirmation_policy"]["minimum_percent"], 95)
                self.assertFalse(other["complete"])

    def test_ambiguous_publication_placement_leaves_the_baseline_unmodified(self):
        source = self.root / COLLECTION
        original = source.read_text()
        anchor = "        self.commit_batches(&runtime, batches, None)?;"
        self.assertIn(anchor, original)
        source.write_text(original.replace(anchor, f"{anchor}\n{anchor}", 1))
        before = {name: digest((self.root / name).read_bytes()) for name in OBSERVER_INPUTS}
        with self.assertRaisesRegex(ValueError, "measured preimage or postimage"):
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
