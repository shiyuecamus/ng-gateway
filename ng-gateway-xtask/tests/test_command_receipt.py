#!/usr/bin/env python3.13
"""Regression tests for final foundation command evidence."""

import copy
from collections import deque
from contextlib import redirect_stdout
from datetime import UTC, datetime, timedelta
import errno
import fcntl
from hashlib import sha256
import io
import json
import os
import signal
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

POLICY = Path(__file__).resolve().parents[1] / "verification"
sys.path.insert(0, str(POLICY))

from check import (COMMANDS_BY_GATE, PLAN_INVARIANTS, PLAN_RULES, ROOT, source_items,
                   digest, require_complete)
from build_receipt import NATIVE_CARGO_EVENTS, build_native_products
from architecture.capture_semantic import discover_scopes, test_macro_scope
from command_receipt import (performance_rows, read_json, verify_architecture, verify_command,
                             verify_configuration, verify_contract_obligations, verify_performance,
                             verify_zero_rule_observations)
from contracts.config_check import BUILD_TARGET, COMPOSE, PACKAGE, TESTS, configuration_artifacts
from catalogue import catalogue
from contracts.contracts_check import contract_obligations
from current_results import capture, capture_storage, require_complete_commands, source_claims, unresolved, verify_structure
from execution import RECEIPT_ENV, WORKER_ROOT_ENV, execute, ordered_measurement_end, run_verifier
from performance.reference_history import LOCAL_CONFIGURATION, verify_input_changes
from release import publish_sdk
from legal_cargo import PROFILES
from architecture.native_test_cases import selected_images
from performance.ingress import (ALLOCATING_INGRESS_HEADER, IDENTIFIED_INGRESS_HEADER, INGRESS_HEADER,
                                 SCANNED_INGRESS_HEADER, ingress_samples)
from performance.delivery import delivery_rows
from performance.dirty import broker_receipts, consume_acknowledgements, matched_observations, parse_trace
from performance.mapped_json import mapped_round
from performance.native_abi import actual_boundaries
from performance.observe_dirty import BASELINE_INPUT_LOSS_RESAMPLES, make_observations
from performance.observe_mapped_json import physical_coverage
from performance.observe_zero_rules import MODBUS_IMAGE, build, collector_window, observed_build_command
from performance.paired_receipt import FROZEN_OBSERVATION_FEATURE, verify_legacy_summary, zero_rule_summary
from release.public_release import PACKAGES, REVISION_LABEL, TAG, UI_GITLINK_LABEL, VERSION, VERSION_LABEL, public_manifests, verify_publication
from public_sdk_journey import package_checksums, qualified_consumers
from release.sdk_staging import VERSION as STAGED_SDK_VERSION, verify_workspace_graph
from rust_cases import cargo_binary_bindings, cargo_test_environment, verify_case
from release.identity import ABI_HEADER, ABI_MAJOR, contract

PERFORMANCE_CONTRACT = read_json(POLICY / "performance/workloads.json")
CANDIDATE_SOURCE = "a" * 64
BASELINE_SOURCE = "b" * 64
WARMUP_NS = 5_000_000_000
DURATION_NS = 20_000_000_000


def performance_input(directory, candidate_accepted=95, candidate_p99=105):
    """Create synthetic ingress unit inputs, including deliberately mislabeled workload rows."""
    workloads = {}
    for workload, name in enumerate(PERFORMANCE_CONTRACT["workloads"]):
        pairs = []
        for pair_id in range(5):
            pair = {"pair": pair_id}
            for index, (side, accepted, p99) in enumerate((
                ("baseline", 100, 100), ("candidate", candidate_accepted, candidate_p99),
            )):
                name_on_disk = f"{name}-{pair_id}-{side}.tsv"
                offset = WARMUP_NS + workload * 10 + pair_id * 2 + index
                (directory / name_on_disk).write_bytes(INGRESS_HEADER + f"{offset}\t{p99}\t{accepted}\t0\n".encode())
                pair[side] = {"trace": name_on_disk, "accepted": accepted,
                              "duration_ns": DURATION_NS, "ingress_p99_ns": p99}
            pairs.append(pair)
        workloads[name] = pairs
    return {"candidate_source_sha256": CANDIDATE_SOURCE, "baseline_source_sha256": BASELINE_SOURCE,
            "profile": "release", "workloads": workloads}


def expected_zero_rules(accepted, latency):
    within_target = latency <= 110
    return {
        "state": "pair_evidence_verified",
        "throughput_ratio": accepted / 100,
        "ingress_p99": {
            "baseline_ns": 100.0, "candidate_ns": float(latency),
            "absolute_delta_ns": float(abs(latency - 100)), "ratio": latency / 100,
            "optimization_target_percent": 110,
            "target_status": "target_met" if within_target else "target_exceeded",
            "tracking_status": "not_required" if within_target else "deviation_recorded",
        },
    }


def compare_performance(directory, comparisons, *, summary=None):
    """Verify the exact set of worker output files in a comparison."""
    (directory / "paired-measurements.json").write_text(json.dumps(comparisons))
    if summary is None:
        candidate = comparisons["workloads"]["zero_rules"][0]["candidate"]
        summary = expected_zero_rules(candidate["accepted"], candidate["ingress_p99_ns"])
    report = {"profile": "release", "zero_rules": summary}
    rows = performance_rows(report, directory.joinpath, CANDIDATE_SOURCE, BASELINE_SOURCE, PERFORMANCE_CONTRACT)
    verify_zero_rule_observations(report, directory.joinpath, PERFORMANCE_CONTRACT, rows["zero_rules"])


class CommandReceipt(unittest.TestCase):
    """Exercise the final verifier independently of the product's coverage state."""

    def test_registered_input_loss_replaces_whole_pair_and_replays_every_attempt(self):
        shape = {"scope": "fixed_dirty", "points": 10_000, "changed": 100}
        lost = {"state": "FAILED", "exit_code": 1, "raw_sha256": {"baseline-terminal.json": "raw-red"}}
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            index = {"suite": "lifecycle", "shapes": [shape], "pairs": 5}
            observed = {}
            physical_order = []

            def collect(folder, _index, role, _shape, _recipe):
                folder.mkdir()
                physical_order.append((folder.name, role))
                start = 2 * len(physical_order)
                path = folder / f"{role}-terminal.json"
                path.write_text(json.dumps({"monotonic_ns": {"start": start, "end": start + 1},
                                            "elapsed_seconds": 1 / 1_000_000_000}))
                if folder.name == "fixed_dirty-10000-100-1-baseline":
                    raise ValueError("original baseline lost its input")
                observed[folder.name] = {
                    "state": "PASSED", "accepted_points": 200, "confirmed_dirty_points": 20, "window_ns": 1,
                    "resources": {edge: {"thermal_state": "matched"} for edge in ("start", "end")},
                    **{name: folder.name + name for name in ("dirty_sha256", "broker_sha256", "ingress_sha256")},
                }
                return observed[folder.name]

            with (patch("performance.observe_dirty.approved_baseline_limits", return_value={}),
                  patch("performance.observe_dirty.observe_round", side_effect=collect),
                  patch("performance.observe_dirty.baseline_input_loss", return_value=lost)):
                measured, = make_observations(work, index, PERFORMANCE_CONTRACT, replay=False)
            self.assertEqual(index[BASELINE_INPUT_LOSS_RESAMPLES], {"1": 1})
            self.assertEqual([role for _, role in physical_order[:6]],
                             ["baseline", "candidate", "baseline", "candidate", "candidate", "baseline"])
            self.assertEqual(len(physical_order), 12)
            self.assertEqual(len(measured["discarded_baseline_input_loss"]), 1)
            self.assertEqual(measured["discarded_baseline_input_loss"][0]["baseline"], lost)
            self.assertEqual(measured["thermally_matched_pairs"], 5)
            self.assertTrue(measured["complete"])

            with (patch("performance.observe_dirty.approved_baseline_limits", return_value={}),
                  patch("performance.observe_dirty.inside", side_effect=lambda path: path.resolve(strict=True)),
                  patch("performance.observe_dirty.baseline_input_loss", return_value=lost),
                  patch("performance.observe_dirty.read_round", side_effect=lambda folder, *_: observed[folder.name])):
                replayed, = make_observations(work, index, PERFORMANCE_CONTRACT, replay=True)
                self.assertEqual(replayed, measured)
                index.pop(BASELINE_INPUT_LOSS_RESAMPLES)
                observed["fixed_dirty-10000-100-1-baseline"] = observed["fixed_dirty-10000-100-1-attempt-2-baseline"]
                with self.assertRaisesRegex(ValueError, "replay omitted"):
                    make_observations(work, index, PERFORMANCE_CONTRACT, replay=True)

    def test_a_candidate_failure_or_unrelated_baseline_failure_is_not_resampled(self):
        shape = {"scope": "fixed_dirty", "points": 10_000, "changed": 100}
        lost = {"state": "FAILED", "exit_code": 1, "raw_sha256": {"baseline-terminal.json": "raw-red"}}
        actual = {"state": "PASSED", "accepted_points": 200, "confirmed_dirty_points": 20, "window_ns": 1,
                  "resources": {edge: {"thermal_state": "matched"} for edge in ("start", "end")},
                  "ingress_sha256": "candidate-ingress", "dirty_sha256": "candidate-dirty", "broker_sha256": "candidate-broker"}
        for mode, effects in (
            ("candidate", (ValueError("baseline"), ValueError("candidate also failed"))),
            ("unrelated_baseline", (ValueError("unknown baseline error"), actual)),
        ):
            index = {"suite": "lifecycle", "shapes": [shape], "pairs": 5}
            evidence = lost if mode == "candidate" else ValueError("collector still progressed")
            with (self.subTest(mode=mode), tempfile.TemporaryDirectory() as directory,
                  patch("performance.observe_dirty.approved_baseline_limits", return_value={}),
                  patch("performance.observe_dirty.observe_round", side_effect=effects) as producer,
                  patch("performance.observe_dirty.baseline_input_loss", side_effect=[evidence])):
                measured, = make_observations(Path(directory), index, PERFORMANCE_CONTRACT, replay=False)
            self.assertEqual(producer.call_count, 2)
            self.assertNotIn(BASELINE_INPUT_LOSS_RESAMPLES, index)
            self.assertNotIn("discarded_baseline_input_loss", measured)
            self.assertFalse(measured["complete"])

    def test_workload_build_keeps_frozen_feature_out_of_the_current_gateway(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "release"
            for checkout in (ROOT, ROOT / "ng-gateway-core" / ".."):
                with self.assertRaisesRegex(ValueError, "Current workload builds require ordinary Release"):
                    build(output, checkout, {}, features=(FROZEN_OBSERVATION_FEATURE,))
                self.assertFalse(output.exists())
        images = {"image": MODBUS_IMAGE}
        current = observed_build_command(images, ())
        self.assertNotIn("--features", current)
        baseline = observed_build_command(images, (FROZEN_OBSERVATION_FEATURE,))
        self.assertEqual(baseline[baseline.index("--features") + 1], FROZEN_OBSERVATION_FEATURE)

    def test_scope_amendment_preserves_exact_git_approval(self):
        approval = "51944fdf1240f6549b9e3b91f0a505e138d261b4"
        blob = "4f404a4b38db20b5efe4df5b2611c0d2f69ea726"
        original = subprocess.check_output(["git", "--no-replace-objects", "cat-file", "blob", blob], cwd=ROOT)
        entries = subprocess.check_output(["git", "--no-replace-objects", "ls-tree", "-r", approval], cwd=ROOT)
        self.assertIn(blob.encode(), entries)
        self.assertEqual(sha256(original).hexdigest(), "a01be93b8bc2a21c0b53674115f28c642d973e4ca2091afcd5739d469e302cc6")

    def test_suite_capture_keeps_requested_raw_evidence(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            target = root / "cargo"
            target.mkdir()
            output = target / "summary.json"
            retained = target / "retained"
            with capture_storage(output, target, str(retained)) as path:
                original = Path(path) / "case.log"
                original.write_text("completed case\n")
            self.assertEqual(original.read_text(), "completed case\n")
            with capture_storage(output, target, str(retained)) as path:
                self.assertNotEqual(Path(path), original.parent)
            with capture_storage(output, target, None) as path:
                transient = Path(path)
                self.assertTrue(transient.is_dir())
            self.assertFalse(transient.exists())
            with self.assertRaisesRegex(ValueError, "escaped the build target"):
                capture_storage(output, target, str(root / "outside"))

    def test_exact_libtest_case_accepts_a_result_after_native_stdout(self):
        name = "both_native_callbacks_retire_with_their_original_logging_run"
        headers = f"\nrunning 1 test\ntest {name} ... INFO native callback worker retired\n"
        summary = "\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;\n"
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary) / "stdout"
            for status, expected in (("ok", True), ("FAILED", False), ("FAILED\nok", False), ("ok\nok", False)):
                with self.subTest(status=status):
                    output.write_text(headers + status + "\n" + summary)
                    self.assertEqual(verify_case(output, name), expected)
                    self.assertFalse(verify_case(output, "another_named_case"))

    def test_native_abi_requires_original_values_and_final_release(self):
        frames = {"accepted": 1000, "committed_batch_ids": [1], "point_key_copy_bytes": 8000}
        rows = []
        for attempt, commit in enumerate((100, 100 + WARMUP_NS, 100 + WARMUP_NS + DURATION_NS), 1):
            rows.extend((
                f"entry\t{commit - 2}\t1\t1\t{attempt}\t5\t0\n",
                f"receive\t{commit - 1}\t1\t1\t{attempt}\t10\t1\t1\t1000\t16000\t8000\n",
                f"commit\t{commit}\t1\t1\t{attempt}\t1000\t1000\n",
                f"release\t{commit + 1}\t1\t1\t{attempt}\t0\n",
            ))
        with tempfile.TemporaryDirectory() as temporary:
            trace = Path(temporary) / "native-abi.tsv"
            trace.write_text("".join(rows))
            observation = PERFORMANCE_CONTRACT["observation"]
            actual = actual_boundaries(trace, "candidate", 1000, observation, frames)
            self.assertEqual(actual["batch_and_lease_ids"], [[1, 1, 2]])
            self.assertEqual(actual["retirements"], 1)
            trace.write_text("".join(rows[:7] + rows[8:]))
            with self.assertRaisesRegex(ValueError, "withheld a returned owner"):
                actual_boundaries(trace, "candidate", 1000, observation, frames)
            rows[6] = rows[6].removesuffix("\t1000\n") + "\t999\n"
            trace.write_text("".join(rows))
            with self.assertRaisesRegex(ValueError, "batch or receiving lease differs"):
                actual_boundaries(trace, "candidate", 1000, observation, frames)

    def test_legacy_native_disposition_is_distinct_from_c_release(self):
        frames = {"accepted": 1000, "committed_batch_ids": [1], "point_key_copy_bytes": 0}
        observation = PERFORMANCE_CONTRACT["observation"]
        rows = []
        end = 100 + WARMUP_NS + DURATION_NS
        for attempt, commit in enumerate((100, 100 + WARMUP_NS, end), 1):
            rows.extend((
                f"entry\t{commit - 2}\t1\t1\t{attempt}\t5\t0\n",
                f"receive\t{commit - 1}\t1\t1\t{attempt}\t0\t0\t1\t1000\t16000\t0\n",
                f"commit\t{commit}\t1\t1\t{attempt}\t1000\t1000\n",
                f"release\t{commit + 1}\t1\t1\t{attempt}\t0\n",
            ))
        with tempfile.TemporaryDirectory() as temporary:
            trace = Path(temporary) / "native-abi.tsv"
            prefix = "".join(rows)
            discarded = (f"entry\t{end + 2}\t1\t1\t4\t5\t0\n"
                         f"receive\t{end + 2}\t1\t1\t4\t0\t0\t1\t1000\t16000\t0\n"
                         f"release\t{end + 3}\t1\t1\t4\t1\n")
            trace.write_text(prefix + discarded)
            actual = actual_boundaries(trace, "baseline", 1000, observation, frames)
            self.assertEqual(actual["discarded_legacy_outcomes_outside_window"], 1)
            with self.assertRaisesRegex(ValueError, "refused release or lost a measured disposition"):
                actual_boundaries(trace, "candidate", 1000, observation, frames)
            trace.write_text(prefix + discarded.replace(f"\t{end + 2}\t", f"\t{end - 2}\t"))
            with self.assertRaisesRegex(ValueError, "refused release or lost a measured disposition"):
                actual_boundaries(trace, "baseline", 1000, observation, frames)

    def test_dirty_trace_requires_the_offered_attempt_and_selected_work(self):
        rows = ["offer\t10\t1\t1\t1\t1\n", "commit\t11\t1\t1\t1\t1\t1000\t0\t1\t8=65534\n",
                "build\t12\t3\t1000\t1\n", "scan\t13\t1\t0\t1\n"]
        with tempfile.TemporaryDirectory() as temporary:
            trace = Path(temporary) / "dirty-delivery.tsv"
            trace.write_text("".join(rows))
            offered, committed, _, scanned, _, _, _, _ = parse_trace(trace)
            self.assertEqual(offered.keys(), committed.keys())
            self.assertEqual(committed[(1, 1, 1, 1)][4], {8: 65534})
            self.assertEqual(scanned, [(13, 1, 0, 1)])
            trace.write_text("".join(rows[1:]))
            with self.assertRaisesRegex(ValueError, "original offered attempt"):
                parse_trace(trace)
            trace.write_text("".join(rows[:-1]) + "scan\t13\t1\t0\t2\n")
            with self.assertRaisesRegex(ValueError, "actual ready queue visits"):
                parse_trace(trace)
            trace.write_text("".join(rows) + "replace\t14\tready\t8\t65534\t65533\n")
            self.assertEqual(parse_trace(trace)[-1][8, 65534], [(14, None, 65533)])

    def test_dirty_delivery_consumes_each_actual_acknowledged_fragment_once(self):
        first, second = ((1, 25), (3, 36)), ((2, 30),)
        acknowledgements = {first: deque([(0, 18, 100)]), second: deque([(0, 19, 175)])}
        self.assertEqual(consume_acknowledgements(acknowledgements, {1: 25, 2: 30, 3: 99}), [])
        self.assertEqual(consume_acknowledgements(acknowledgements, {1: 25, 2: 30, 3: 36}),
                         [(0, 18, 100), (0, 19, 175)])
        self.assertEqual(consume_acknowledgements(acknowledgements, {1: 25, 2: 30, 3: 36}), [])

    @staticmethod
    def dirty_ack(packet, samples):
        payload = {"meter": [{"ts": 1234, "values": {
            name: {"value": value, "updateKind": kind, "freshness": freshness}
            for name, (value, kind, freshness) in samples.items()
        }}]}
        return json.dumps({"connection": 1, "packet": packet, "lane": 0, "sent_ns": packet * 3,
                           "broker_ack_ns": packet * 3 + 1, "ack_ns": packet * 3 + 2,
                           "payload": json.dumps(payload)}) + "\n"

    def test_dirty_observation_requires_the_right_ack_within_the_drain_boundary(self):
        measured = "aaaaaaaa-0000-0000-0000-000000000001"
        retirement = "aaaaaaaa-0000-0000-0000-000000000002"
        observation = (65534, "observation", "current")
        freshness = (65534, "freshness", "recovering")
        delivered = self.dirty_ack(1, {"value": observation})
        shutdown = self.dirty_ack(2, {"value": freshness})
        other = self.dirty_ack(3, {"other": (65530, "observation", "current")})
        dirty = {(8, 65534): 4}
        with tempfile.TemporaryDirectory() as directory:
            trace, broker = (Path(directory) / file for file in ("dirty-delivery.tsv", "broker.jsonl"))
            trace.write_text(f"submit\t5\t{measured}\t1\t8=65534:observation:current\n"
                             f"complete\t6\t{measured}\t1\n"
                             f"submit\t25\t{retirement}\t1\t8=65534:freshness:recovering\n"
                             f"complete\t26\t{retirement}\t1\n")
            _, _, _, _, _, submissions, completions, _ = parse_trace(trace, typed_submissions=True)
            broker.write_text(delivered + shutdown)
            receipts, prefix, tail = broker_receipts(broker, "meter", {"value": 8, "other": 9}, len(delivered),
                                                    typed_submissions=True)
            observed, proved, _ = matched_observations(dirty, submissions, completions, receipts, typed_submissions=True)
            self.assertEqual(observed, {(8, 65534): measured})
            self.assertEqual([str(identity) for identity in proved], [measured])
            self.assertEqual((prefix, tail), (1, 1))
            for before_drain, after_drain in ((other, ""), (other + shutdown, ""), (other, delivered)):
                with self.subTest(before_drain=before_drain, after_drain=after_drain):
                    broker.write_text(before_drain + after_drain)
                    receipts, _, _ = broker_receipts(broker, "meter", {"value": 8, "other": 9}, len(before_drain),
                                                     typed_submissions=True)
                    with self.assertRaisesRegex(ValueError, "lacks an independent retained broker ACK"):
                        matched_observations(dirty, submissions, completions, receipts, typed_submissions=True)

    def test_dirty_mixed_packet_scores_only_current_observations(self):
        attempt = "bbbbbbbb-0000-0000-0000-000000000001"
        values = {"value": (65534, "observation", "current"), "retiring": (65530, "freshness", "recovering")}
        with tempfile.TemporaryDirectory() as directory:
            trace, broker = (Path(directory) / file for file in ("dirty-delivery.tsv", "broker.jsonl"))
            trace.write_text(f"submit\t5\t{attempt}\t2\t8=65534:observation:current\t9=65530:freshness:recovering\n"
                             f"complete\t6\t{attempt}\t1\n")
            _, _, _, _, _, submissions, completions, _ = parse_trace(trace, typed_submissions=True)
            packet = self.dirty_ack(1, values)
            broker.write_text(packet)
            receipts, _, _ = broker_receipts(broker, "meter", {"value": 8, "retiring": 9}, len(packet),
                                             typed_submissions=True)
            delivered, _, _ = matched_observations({(8, 65534): 4, (9, 65530): 3}, submissions, completions, receipts,
                                                typed_submissions=True)
            self.assertEqual(delivered, {(8, 65534): attempt})
            wrong = self.dirty_ack(1, {**values, "retiring": (65530, "observation", "current")})
            broker.write_text(wrong)
            receipts, _, _ = broker_receipts(broker, "meter", {"value": 8, "retiring": 9}, len(wrong),
                                             typed_submissions=True)
            with self.assertRaisesRegex(ValueError, "lacks an independent retained broker ACK"):
                matched_observations({(8, 65534): 4}, submissions, completions, receipts, typed_submissions=True)
            trace.write_text(f"submit\t5\t{attempt}\t2\t8=65534\t9=65530\n")
            with self.assertRaisesRegex(ValueError, "original sample classification"):
                parse_trace(trace, typed_submissions=True)

    def test_dirty_mixed_submission_requires_each_pure_fragment_once(self):
        mixed = "cccccccc-0000-0000-0000-000000000001"
        pure_state = "cccccccc-0000-0000-0000-000000000002"
        source_ack = self.dirty_ack(1, {"value": (65000, "observation", "current")})
        state_ack = self.dirty_ack(2, {"state": (300, "freshness", "recovering")})
        points = {"value": 8, "state": 9}
        dirty = {(8, 65000): 4}
        mixed_trace = (f"submit\t8\t{mixed}\t2\t8=65000:observation:current\t9=300:freshness:recovering\n"
                       f"complete\t9\t{mixed}\t1\n")
        with tempfile.TemporaryDirectory() as directory:
            trace, broker = (Path(directory) / file for file in ("dirty-delivery.tsv", "broker.jsonl"))
            trace.write_text(mixed_trace)
            broker.write_text(source_ack + state_ack)
            _, _, _, _, _, submitted, completed, _ = parse_trace(trace, typed_submissions=True)
            receipts, _, _ = broker_receipts(broker, "meter", points, len(source_ack + state_ack), typed_submissions=True)
            delivered, _, fragmented = matched_observations(dirty, submitted, completed, receipts, typed_submissions=True)
            self.assertEqual((delivered, fragmented), ({(8, 65000): mixed}, 1))
            self.assertFalse(any(receipts.values()))
            for raw, cutoff in ((source_ack, len(source_ack)), (source_ack + state_ack, len(source_ack))):
                with self.subTest(captured_bytes=len(raw)):
                    broker.write_text(raw)
                    receipts, _, _ = broker_receipts(broker, "meter", points, cutoff, typed_submissions=True)
                    with self.assertRaisesRegex(ValueError, "lacks an independent retained broker ACK"):
                        matched_observations(dirty, submitted, completed, receipts, typed_submissions=True)
            trace.write_text(f"submit\t5\t{pure_state}\t1\t9=300:freshness:recovering\n"
                             f"complete\t6\t{pure_state}\t1\n" + mixed_trace)
            _, _, _, _, _, submitted, completed, _ = parse_trace(trace, typed_submissions=True)
            broker.write_text(state_ack + source_ack)
            receipts, _, _ = broker_receipts(broker, "meter", points, len(state_ack + source_ack), typed_submissions=True)
            with self.assertRaisesRegex(ValueError, f"{mixed} lacks an independent retained broker ACK"):
                matched_observations(dirty, submitted, completed, receipts, typed_submissions=True)

    def test_legacy_dirty_ack_ignores_absent_values_on_freshness(self):
        source_ack = self.dirty_ack(1, {"value": (65000, "observation", "current")})
        state = json.loads(self.dirty_ack(2, {"other": (300, "freshness", "recovering")}))
        payload = json.loads(state["payload"])
        del payload["meter"][0]["values"]["other"]["value"]
        state["payload"] = json.dumps(payload)
        with tempfile.TemporaryDirectory() as directory:
            broker = Path(directory) / "broker.jsonl"
            broker.write_text(source_ack + json.dumps(state) + "\n")
            receipts, prefix, tail = broker_receipts(broker, "meter", {"value": 8, "other": 9}, len(source_ack))
            self.assertEqual((prefix, tail), (1, 1))
            self.assertEqual(set(receipts), {((8, 65000),)})

    def test_semantic_site_survives_byte_shifts_and_rejects_ambiguity(self):
        with tempfile.TemporaryDirectory(dir=ROOT / "target") as folder:
            path = Path(folder) / "lib.rs"
            registry = Path(folder) / "scopes.toml"
            name = path.relative_to(ROOT).as_posix()
            registry.write_text(
                '[scopes.macros]\nsources = []\n[[scopes.macros.targets]]\n'
                f'file = "{name}"\n'
                'checks = [{kind = "expand_macro", symbol = "impl_downcast", owner = "driver"}]\n'
            )
            prefix = "// 位移 impl_downcast!(sync Driver);\nimpl_downcast!(sync Other);\nfn driver() { ".encode()
            invocation = b"impl_downcast!(sync Driver);"
            path.write_bytes(prefix + invocation + b"}")
            group = discover_scopes(registry)["scopes"]["macros"]
            self.assertEqual(group["files"][0]["queries"], [
                {"kind": "expand_macro", "span": {"start": len(prefix), "end": len(prefix) + 13}},
            ])
            for invalid in (prefix, prefix + invocation * 2):
                path.write_bytes(invalid + b"}")
                with self.assertRaisesRegex(ValueError, "Missing or ambiguous"):
                    discover_scopes(registry)

    def test_allocator_expansion_belongs_only_to_the_sdk_test_target(self):
        owner = "ng-gateway-sdk/src/lib.rs"
        source = "ng-gateway-sdk/src/measurement.rs"
        with self.assertRaisesRegex(ValueError, "Missing or ambiguous Cargo test owner"):
            test_macro_scope({source: "included"}, {})
        scope = test_macro_scope({source: "included"}, {owner: ROOT / "ng-gateway-sdk"})
        self.assertEqual(scope["source_units"], {source: owner})
        row, = scope["scopes"]["layout-in-tests"]["files"]
        self.assertEqual([q["kind"] for q in row["queries"]], ["module_contexts", "expand_macro"])

    def test_native_case_image_must_match_the_same_release_build(self):
        package = "ng-gateway-northward/opcua-server"
        with tempfile.TemporaryDirectory() as directory:
            target = Path(directory).resolve()
            image = target / "release" / "libng_plugin_opcua_server.so"
            image.parent.mkdir()
            image.write_bytes(b"native image produced by Cargo")
            record = {"reason": "compiler-artifact", "profile": {"test": False},
                      "target": {"crate_types": ["cdylib"]},
                      "manifest_path": str(ROOT / package / "Cargo.toml"),
                      "filenames": [str(image)]}
            images = {str(image): digest(image)}
            self.assertEqual(selected_images([record], target, images), {package: image})
            image.write_bytes(b"changed after the Release build")
            with self.assertRaisesRegex(ValueError, "differs from the current Release build"):
                selected_images([record], target, images)

    def test_replayed_integration_tests_select_the_producers_binary(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            manifest = str(ROOT / "ng-gateway-bin/Cargo.toml")
            selected = {}
            for cohort in ("first", "second"):
                target = root / cohort
                binary = target / "release/ng-gateway-bin"
                binary.parent.mkdir(parents=True)
                binary.write_bytes(cohort.encode())
                event = {"reason": "compiler-artifact", "manifest_path": manifest,
                         "executable": str(binary), "profile": {"test": False},
                         "target": {"name": "ng-gateway-bin", "kind": ["bin"]}}
                selected[cohort] = cargo_binary_bindings([event], target)[manifest]
            key = "CARGO_BIN_EXE_ng-gateway-bin"
            with patch.dict(os.environ, {key: str(selected["first"]["ng-gateway-bin"])}):
                self.assertEqual(Path(cargo_test_environment(selected["second"])[key]).read_bytes(), b"second")
            with self.assertRaisesRegex(ValueError, "escaped its build"):
                cargo_binary_bindings([event], root / "first")

    def test_native_products_pin_already_emitted_images_with_the_workspace_sdk(self):
        sdk = str(ROOT / "ng-gateway-sdk/Cargo.toml")
        package = f"path+file://{Path(sdk).parent}#0.2.0"
        plugin = str(ROOT / "ng-gateway-northward/thingsboard/Cargo.toml")
        compiled = {"reason": "compiler-artifact", "package_id": package, "manifest_path": sdk,
                    "profile": {"test": False}, "features": [],
                    "target": {"name": "ng_gateway_sdk", "crate_types": ["lib"]}}
        script = {"reason": "build-script-executed", "package_id": package,
                  "env": [["NG_SDK_BUILD_ID", "d" * 64]]}
        missing = {"reason": "compiler-artifact", "manifest_path": plugin, "profile": {"test": True},
                   "target": {"crate_types": ["cdylib"]}}
        built = {**missing, "profile": {"test": False}}
        existing = {**built, "manifest_path": str(ROOT / "ng-gateway-southward/modbus/Cargo.toml")}
        tests = [compiled, script, missing, existing]
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            logs = root / NATIVE_CARGO_EVENTS

            def record(sdk_script):
                events = [compiled, sdk_script, built, existing, {"reason": "build-finished", "success": True}]
                logs.write_text("\n".join(map(json.dumps, events)) + "\n")

            record(script)
            terminal = {"state": "PASSED", "exit_code": 0}
            with patch("build_receipt.execute", return_value=terminal) as execute_build:
                selected, _ = build_native_products(root, root, tests, "2")
                self.assertEqual(selected, [built, existing])
                self.assertEqual(execute_build.call_args.args[2], root / "artifacts")
                self.assertEqual(execute_build.call_args.kwargs["environment"]["CARGO_BUILD_BUILD_DIR"], str(root))
                argv = execute_build.call_args.args[0]
                self.assertNotIn("--features", argv)
                record({**script, "env": [["NG_SDK_BUILD_ID", "e" * 64]]})
                with self.assertRaisesRegex(ValueError, "Native products used SDK features"):
                    build_native_products(root, root, tests, "2")

    def test_contract_rule_evidence_rejects_another_registered_case(self):
        observed = contract_obligations(catalogue("contracts"))
        verify_contract_obligations(observed)

        replaced = copy.deepcopy(observed)
        replaced["CT008"][0] = "app-delete-rollback-cause"
        repeated = copy.deepcopy(observed)
        repeated["CT006"].append(repeated["CT006"][0])
        missing_case = copy.deepcopy(observed)
        missing_case["CT007"].pop()
        missing_rule = {rule: cases for rule, cases in observed.items() if rule != "CT001"}
        additional = copy.deepcopy(observed)
        additional["CT003"].append("user-page-actual-gateway")
        wrong_type = {**observed, "CT005": "app-delete-rollback-cause"}
        for malformed in (replaced, repeated, missing_case, missing_rule, additional, wrong_type):
            with self.subTest(malformed=malformed), self.assertRaisesRegex(ValueError, "contract obligation"):
                verify_contract_obligations(malformed)

    def test_worker_wrong_command_and_nonzero_exit_are_rejected(self):
        command = "cargo xtask verify contracts"
        for argv, status, expected in (
            (["python3.13", "-B", str(POLICY / "contracts/contracts_check.py"), "--worker", "run"], 0, "not the normal CLI"),
            (["cargo", "xtask", "verify", "schema"], 0, "not the normal CLI"),
            (command.split(), 1, "did not finish successfully"),
        ):
            with self.subTest(argv=argv), self.assertRaisesRegex(ValueError, expected):
                verify_command(command, {"argv": argv, "cwd": str(ROOT), "exit_code": status}, None, None)

    def test_normal_success_requires_same_run_snapshot(self):
        command = "cargo xtask verify config"
        terminal = {
            "argv": command.split(), "cwd": str(ROOT), "exit_code": 0, "environment_stop": None,
            "external_signal": None, "runner_error": None, "unretired_group_members_after_leader_exit": 0,
        }
        with self.assertRaisesRegex(ValueError, "same-run source snapshot"):
            verify_command(command, terminal, Path("run/command.log"), Path("other/workspace-inputs.json"))

    def test_configuration_selects_the_executable_for_each_test_profile(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary).resolve()
            target = directory / "target"
            release = target / "release"
            dependencies = release / "deps"
            dependencies.mkdir(parents=True)
            products = directory / "artifacts"
            (products / "release").mkdir(parents=True)
            host = products / "release" / PACKAGE
            host_test = dependencies / f"{PACKAGE}-unit"
            integration = dependencies / BUILD_TARGET
            duplicate = products / "release" / f"{PACKAGE}-duplicate"
            for path in (host, host_test, integration, duplicate):
                path.write_text(path.name)

            root = ROOT / PACKAGE
            manifest = root / "Cargo.toml"
            package_id = f"path+{root.as_uri()}#0.0.0-boot"
            package = {"id": package_id, "name": PACKAGE, "manifest_path": str(manifest)}
            metadata = json.dumps({"workspace_members": [package_id], "packages": [package]})

            def artifact(path, name, kind, test):
                return {"reason": "compiler-artifact", "package_id": package_id, "manifest_path": str(manifest),
                        "target": {"name": name, "kind": [kind]}, "profile": {"test": test},
                        "executable": str(path)}

            events = [
                artifact(host_test, PACKAGE, "bin", True),
                artifact(host, PACKAGE, "bin", False),
                artifact(integration, BUILD_TARGET, "test", True),
            ]
            report = {
                "build": {"artifact_target": str(products)},
                "tests": sorted(TESTS),
                "compose": [{"file": file} for file in COMPOSE],
                "helm": [{"runtime_overrides": flag} for flag in (False, True)],
                "executables_sha256": {str(path): digest(path) for path in (host, integration)},
            }
            lines = [f"test {name} ... ok" for name in sorted(TESTS)]
            lines.append(f"test result: ok. {len(TESTS)} passed; 0 failed; 0 ignored; 0 measured")
            (directory / "config-tests.stdout").write_text("\n".join(lines) + "\n")

            builds = directory / "cargo-artifacts.stdout"

            def resolve(current):
                recorded = [*current, {"reason": "build-finished", "success": True}]
                builds.write_text("\n".join(map(json.dumps, recorded)) + "\n")
                with (patch.dict("os.environ", {"CARGO_TARGET_DIR": str(target)}),
                      patch("contracts.config_check.command", return_value=metadata)):
                    return configuration_artifacts(directory, SimpleNamespace(manifest=report["build"]))

            with self.subTest(outcome="worker"):
                self.assertEqual(resolve(events), ({PACKAGE: host, BUILD_TARGET: integration}, root))
            with self.subTest(outcome="receipt"):
                verify_configuration(report, directory.joinpath, events, target)

            for bad in ([events[0], events[2]], [*events, artifact(duplicate, PACKAGE, "bin", False)]):
                with self.subTest(outcome="missing or ambiguous host", events=len(bad)):
                    with self.assertRaisesRegex(ValueError, PACKAGE):
                        resolve(bad)
                    with self.assertRaisesRegex(ValueError, PACKAGE):
                        verify_configuration(report, directory.joinpath, bad, target)

    def test_current_summary_rejects_missing_commands_or_empty_success(self):
        source = {"source_sha256": "a" * 64, "toolchain": "fixture", "source_bindings_sha256": "b" * 64}
        commands = [{"command": name, "state": "FAILED", "exit_code": 1, "coverage": "incomplete"}
                    for name in COMMANDS_BY_GATE.values()]
        summary = {"schema_version": 1, "suite": "foundation", **source,
                   "release": {"source_sha256": source["source_sha256"], "exit_code": 0,
                               "cargo_events_sha256": "c" * 64},
                   "commands": commands}
        verify_structure(summary, source)
        with self.assertRaisesRegex(ValueError, "current command result set"):
            verify_structure({**summary, "commands": commands[:-1]}, source)
        commands[0].update(state="PASSED", exit_code=0, coverage="complete")
        with self.assertRaisesRegex(ValueError, "lacks a verified successful result"):
            verify_structure(summary, source)

    @patch("performance.observe_dirty.approved_baseline_limits", return_value={})
    def test_completion_requires_current_clippy_and_embedded_ui(self, _limits):
        sha = "b" * 64
        checkout = "a" * 40
        result = {
            "release": {"exit_code": 0, "tests": {"suites": 2, "passed": 3, "failed": 0}, "ui_tree": sha},
            "suite": "foundation",
            "semantic_scopes": {"state": "PASSED", "fixture_qualification_exit": 0},
            "commands": [{"command": name, "coverage": "complete"} for name in COMMANDS_BY_GATE.values()],
            "ui_checkout": {"head": checkout, "gitlink": checkout, "clean": True},
            "cargo_profiles": {"state": "PASSED", "profiles": {
                name: {"roots": 1, "units": 1, "events_sha256": sha} for name in PROFILES}},
            "quality_checks": {label: {"state": "PASSED", "exit_code": 0, "stdout_sha256": sha}
                               for label in ("fmt", "ui_artifact", "ui_lint", "ui_unit", "ui_typecheck",
                                             "ui_e2e_typecheck", "ui_declarations")},
        }
        result["quality_checks"]["ui_declarations"]["artifact_sha256"] = sha
        result["quality_checks"]["ui_artifact"]["tree"] = sha
        result["quality_checks"]["ui_unit"].update(suites=1, tests=1)
        require_complete_commands(result)
        incomplete = copy.deepcopy(result)
        del incomplete["quality_checks"]["ui_declarations"]["artifact_sha256"]
        with self.assertRaisesRegex(ValueError, "Missing compiled UI declaration"):
            require_complete_commands(incomplete)
        with self.assertRaisesRegex(ValueError, "Compiler evidence is incomplete"):
            require_complete_commands({**result, "semantic_scopes": {"state": "PASSED", "fixture_qualification_exit": 1}})
        result["quality_checks"]["ui_artifact"]["tree"] = "c" * 64
        with self.assertRaisesRegex(ValueError, "verified embedded UI tree"):
            require_complete_commands(result)
        result["cargo_profiles"]["profiles"].pop("bench_opcua")
        with self.assertRaisesRegex(ValueError, "four strict Clippy"):
            require_complete_commands(result)

    def test_architecture_result_cannot_replace_system_and_performance(self):
        with self.assertRaisesRegex(ValueError, "Scoped results"):
            require_complete_commands({"suite": "architecture"})
        with self.assertRaisesRegex(ValueError, "command inventory"):
            require_complete_commands({"suite": "foundation", "commands": [
                {"command": COMMANDS_BY_GATE[name]} for name in ("contracts", "architecture", "audit")
            ]})

    def test_completion_rejects_a_missing_approved_fixed_change_result(self):
        result = {
            "release": {"exit_code": 0},
            "suite": "foundation",
            "semantic_scopes": {"state": "PASSED", "fixture_qualification_exit": 0},
            "commands": [{"command": name, "coverage": "complete"} for name in COMMANDS_BY_GATE.values()],
        }
        with patch("performance.observe_dirty.approved_baseline_limits", return_value={(10_000, 1): {}}):
            with self.assertRaisesRegex(ValueError, "lacks actual fixed-change outcomes"):
                require_complete_commands(result)

    def test_capture_writes_all_commands_into_the_current_summary(self):
        current = {"source_sha256": "a" * 64, "toolchain": "fixture", "source_bindings_sha256": "b" * 64}
        with tempfile.TemporaryDirectory() as temporary:
            target = Path(temporary).resolve()
            output = target / "foundation" / "current-results.json"
            executed = []

            def prepare(release, workspace, *, run_tests):
                self.assertTrue(workspace and run_tests)
                (release / "build-receipt.json").write_text(
                    json.dumps({**current, "cargo_events_sha256": "c" * 64}))
                artifact_events = b'{"reason":"build-finished","success":true}\n'
                (release / "workspace-tests.json").write_text(
                    json.dumps({"test_stdout_start_bytes": len(artifact_events)}))
                (release / "cargo-test.stdout").write_bytes(artifact_events +
                    b"test result: FAILED. 2 passed; 1 failed; 3 ignored; 0 measured\n")
                return 101

            def summarize(command, directory, inputs):
                executed.append(command)
                return {"command": command, "state": "FAILED", "coverage": "incomplete", "exit_code": 1}

            with (patch("current_results.summary_path", return_value=output),
                  patch("current_results.target", return_value=target),
                  patch("current_results.identity", return_value=(current, {})),
                  patch("current_results.prepare", side_effect=prepare),
                  patch("current_results.quality_checks", return_value={}),
                  patch("current_results.summarize", side_effect=summarize),
                  redirect_stdout(io.StringIO())):
                result = capture()
            self.assertEqual(read_json(output), result)
            self.assertEqual(executed[0], COMMANDS_BY_GATE["contracts"])
            self.assertEqual([row["command"] for row in result["commands"]], list(COMMANDS_BY_GATE.values()))
            self.assertEqual(result["release"]["exit_code"], 101)
            self.assertEqual(result["release"]["tests"], {"suites": 1, "passed": 2, "failed": 1, "ignored": 3})
            self.assertEqual(list(output.parent.iterdir()), [output])

    def test_missing_current_results_remain_open(self):
        with tempfile.TemporaryDirectory() as directory:
            empty = Path(directory) / "missing-current-results.json"
            with (patch("current_results.summary_path", return_value=empty),
                  self.assertRaisesRegex(ValueError, "results are missing")):
                require_complete()

    def test_complete_requires_verified_commands_and_all_source_assignments(self):
        with patch("current_results.verify") as verified:
            require_complete()
        verified.assert_called_once_with(required=True)
        self.assertEqual(len(source_items()), 20)
        with patch.dict("check.OBLIGATIONS", {}, clear=True), self.assertRaises(ValueError):
            source_items()

    def test_summary_distinguishes_test_and_product_paths_without_copying_raw_code(self):
        site = {"file": "example.rs", "line": 9, "column": 3, "rule_id": "RS001",
                "rule": "qualified_type", "expected_name": "Thing", "raw": "not part of the summary"}
        report = {"compiled_use_sites": {"findings": [site]},
                  "module_layout": {"compiled_test_use_sites": {"findings": [{**site, "line": 30}]}}}
        diagnostics = unresolved(report)["rust_use_sites"]
        self.assertEqual(diagnostics["default"]["count"], 1)
        self.assertEqual(diagnostics["default"]["locations"][0]["line"], 9)
        self.assertEqual(diagnostics["test"]["locations"][0]["line"], 30)
        self.assertNotIn("raw", diagnostics["default"]["locations"][0])

    def test_current_summary_rejects_a_missing_source_rule_or_invariant(self):
        source = {"source_sha256": "a" * 64, "toolchain": "fixture", "source_bindings_sha256": "b" * 64}
        commands = [{"command": command, "state": "PASSED", "exit_code": 0, "worker_exit": 0,
                     "coverage": "complete", "report_sha256": "c" * 64, "claims": {
                         "sources": sorted(source_claims(command.split()[3])),
                         "rules": sorted(PLAN_RULES) if gate == "audit" else [],
                         "invariants": sorted(PLAN_INVARIANTS) if gate == "system" else [],
                     }} for gate, command in COMMANDS_BY_GATE.items()]
        summary = {"schema_version": 1, "suite": "foundation", **source,
                   "release": {"source_sha256": source["source_sha256"], "exit_code": 0,
                               "cargo_events_sha256": "d" * 64}, "commands": commands}
        verify_structure(summary, source)
        for gate, key in (("contracts", "sources"), ("audit", "rules"), ("system", "invariants")):
            incomplete = copy.deepcopy(summary)
            row = next(row for row in incomplete["commands"] if row["command"] == COMMANDS_BY_GATE[gate])
            missing = row["claims"][key].pop()
            with self.subTest(missing=missing), self.assertRaisesRegex(ValueError, missing):
                verify_structure(incomplete, source)
        with (patch("release.public_release.request") as lookup,
              self.assertRaisesRegex(ValueError, "Missing current public release results")):
            verify_publication(None, source["source_sha256"])
        lookup.assert_not_called()

    def test_strict_audit_requires_all_current_family_results(self):
        counts = {"hard": 0, "review": 0}
        report = {
            "suite": "foundation", "scope": "function_review_audit", "coverage": "complete", "authored_source_sha256": "a" * 64,
            "protocol_boundaries": {"status": "checked", "overview": {}},
            "public_paths": {"status": "checked", "count": 12},
            "test_layout": {"status": "checked", "count": 3},
            "source_failures": [], "missing_semantic_scopes": [], "missing_full_coverage_proofs": [],
            "qualified_rule_ids": sorted(PLAN_RULES), "unqualified_rule_ids": [], "rule_qualification_failures": {},
            "require_reviewed": True, "authored_reviews": [], "findings": [],
            "module_layout": {"coverage": "complete", "target_roots": 2, "source_files": 3,
                              "named_contexts": 2, "declarations_resolved": 2, "findings": [], "deferred": [],
                              "unreached_sources": []},
            "family_reports": {
                family: {"coverage": "complete", "authored_rows": counts.copy(), "other_producer_rows": counts.copy(),
                         "rules_inspected": sorted(key for key in PLAN_RULES if key.startswith(family))}
                for family in ("AR", "RS", "FD", "CT")
            },
        }
        verify_architecture(report, strict=True)
        for change, error in (
            (lambda row: row.update(coverage="incomplete"), "Incomplete command report"),
            (lambda row: row.pop("module_layout"), "module layout report"),
            (lambda row: row.pop("protocol_boundaries"), "protocol boundary check"),
            (lambda row: row.pop("public_paths"), "public_paths check"),
            (lambda row: row["public_paths"].update(count=0), "public_paths check"),
            (lambda row: row["test_layout"].update(status="violation", reason="wrong target"), "test_layout check"),
            (lambda row: row.pop("test_layout"), "test_layout check"),
            (lambda row: row["module_layout"].update(findings=[{"kind": "parent_requires_mod_rs"}]), "module layout report"),
            (lambda row: row["module_layout"].update(deferred=[{"kind": "include_requires_expansion"}]), "module layout report"),
            (lambda row: row["module_layout"].update(unreached_sources=["src/unbound.rs"]), "module layout report"),
            (lambda row: row["module_layout"].update(coverage="authored_cargo_module_graph"), "module layout report"),
            (lambda row: row["family_reports"].pop("CT"), "function_review_audit family reports"),
            (lambda row: row["missing_full_coverage_proofs"].append("complete_cargo_unit_and_cfg_inventory"), "missing checks"),
            (lambda row: row["qualified_rule_ids"].remove("RS001"), "RS001"),
            (lambda row: row["rule_qualification_failures"].update(case="missing"), "missing checks"),
            (lambda row: row["family_reports"]["CT"]["other_producer_rows"].update(hard=1), "complete CT report"),
            (lambda row: row["family_reports"]["CT"]["rules_inspected"].pop(), "strict audit CT rules"),
            (lambda row: row["authored_reviews"].append({}), "pending or expired reviews"),
        ):
            candidate = copy.deepcopy(report)
            change(candidate)
            with self.subTest(error=error), self.assertRaisesRegex(ValueError, error):
                verify_architecture(candidate, strict=True)

    def test_performance_records_latency_and_preserves_hard_gates(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            for p99 in (90, 105, 106, 110, 111, 196):
                with self.subTest(p99=p99):
                    comparison = performance_input(directory, 95, p99)
                    compare_performance(directory, comparison)
            with self.assertRaisesRegex(ValueError, "hard minimum"):
                compare_performance(directory, performance_input(directory, 94, 196))

            report = performance_input(directory, 95, 111)
            wrong = expected_zero_rules(95, 111)
            wrong["ingress_p99"]["target_status"] = "target_met"
            with self.assertRaisesRegex(ValueError, "decision differs"):
                compare_performance(directory, report, summary=wrong)
            with self.assertRaisesRegex(ValueError, "decision differs"):
                compare_performance(directory, report, summary={})

            report["workloads"]["zero_rules"].pop()
            with self.assertRaisesRegex(ValueError, "Too few independent zero-rule comparison pairs"):
                compare_performance(directory, report)

    def test_full_performance_rejects_generic_ingress_workload_labels(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            comparison = performance_input(directory)
            (directory / "paired-measurements.json").write_text(json.dumps(comparison))
            with self.assertRaisesRegex(ValueError, "zero_rules is missing its dedicated original receipt"):
                verify_performance({"profile": "release"}, directory.joinpath,
                                   CANDIDATE_SOURCE, BASELINE_SOURCE, {})

    def test_historical_terminal_must_match_raw_legacy_limits(self):
        policy = PERFORMANCE_CONTRACT["comparison"]
        frames = {
            "baseline": [{"accepted": 100, "duration_ns": 10**9, "p99_ns": 100}] * 5,
            "candidate": [{"accepted": 95, "duration_ns": 10**9, "p99_ns": 106}] * 5,
        }
        for key, value in (("minimum_pairs", 4), ("throughput_retained_percent_minimum", 94),
                           ("historical_zero_rules_ingress_p99_ratio_percent_maximum", 106),
                           ("zero_rules_ingress_p99_optimization_target_percent", 111)):
            with self.subTest(key=key), self.assertRaisesRegex(ValueError, "policy differs"):
                zero_rule_summary(frames, {**policy, key: value})
        summary, rates, p99 = zero_rule_summary(frames, policy)
        self.assertEqual(summary, expected_zero_rules(95, 106))
        old = {"baseline_medians": {"points_per_second": 100.0, "ingress_p99_ns": 100.0},
               "candidate_medians": {"points_per_second": 95.0, "ingress_p99_ns": 106.0},
               "throughput_ratio": 0.95, "ingress_p99_ratio": 1.06, "terminal": "THRESHOLD_FAILED"}
        self.assertEqual(verify_legacy_summary(old, summary, rates, p99, policy), "THRESHOLD_FAILED")
        for terminal in ("PASSED", "FAILED", "INTERRUPTED"):
            with self.subTest(terminal=terminal), self.assertRaisesRegex(ValueError, "Historical Modbus terminal"):
                verify_legacy_summary({**old, "terminal": terminal}, summary, rates, p99, policy)
        with self.assertRaisesRegex(ValueError, "Historical Modbus terminal"):
            verify_legacy_summary({**old, "ingress_p99_ratio": 1.05}, summary, rates, p99, policy)

    def test_performance_requires_distinct_raw_observations_and_frozen_baseline(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            comparisons = performance_input(directory)
            first = comparisons["workloads"]["zero_rules"][0]
            candidate = first["candidate"]
            trace = candidate["trace"]
            candidate.pop("trace")
            with self.assertRaisesRegex(ValueError, "Missing raw ingress observation"):
                compare_performance(directory, comparisons)
            candidate.update(trace="../" + trace)
            with self.assertRaisesRegex(ValueError, "Missing raw ingress observation"):
                compare_performance(directory, comparisons)
            candidate.update(trace=trace, accepted=100)
            with self.assertRaisesRegex(ValueError, "Ingress summary differs from raw data"):
                compare_performance(directory, comparisons)
            candidate["accepted"] = 95
            comparisons["baseline_source_sha256"] = "c" * 64
            with self.assertRaisesRegex(ValueError, "frozen baseline"):
                compare_performance(directory, comparisons)
            comparisons["baseline_source_sha256"] = BASELINE_SOURCE
            (directory / trace).write_bytes(INGRESS_HEADER + b"5000000000\t105\t95\t1\n")
            with self.assertRaisesRegex(ValueError, "contains failures"):
                compare_performance(directory, comparisons)
            (directory / trace).write_bytes((directory / first["baseline"]["trace"]).read_bytes())
            with self.assertRaisesRegex(ValueError, "Reused raw ingress observation"):
                compare_performance(directory, comparisons)

    def test_ingress_samples_require_valid_window_and_count_commits(self):
        observation = PERFORMANCE_CONTRACT["observation"]
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "ingress.tsv"
            path.write_bytes(INGRESS_HEADER + b"5000000001\t15\t1\t1\n5000000000\t10\t2\t0\n"
                             b"5000000002\t999\t0\t3\n24999999999\t25\t7\t0\n")
            self.assertEqual(ingress_samples(path, observation), {
                "accepted": 10, "failed": 4, "duration_ns": DURATION_NS,
                "p50_ns": 15, "p95_ns": 25, "p99_ns": 25, "p100_ns": 25,
            })
            for row, reason in (
                (b"4999999999\t10\t1\t0\n", "invalid publication time"),
                (b"25000000000\t10\t1\t0\n", "invalid publication time"),
                (b"5000000000\t10\t0\t0\n", "invalid publication time or count"),
                (b"5000000000\t10\t-1\t0\n", "Invalid ingress observation"),
                (b"5000000000\t10\t1\t0", "Invalid ingress observation"),
                (b"5000000000\t10\t0\t3\n", "no accepted batches"),
                (b"", "no accepted batches"),
            ):
                path.write_bytes(INGRESS_HEADER + row)
                with self.subTest(row=row), self.assertRaisesRegex(ValueError, reason):
                    ingress_samples(path, observation)

    def test_ingress_counts_actual_allocation_columns(self):
        observation = PERFORMANCE_CONTRACT["observation"]
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "ingress.tsv"
            first = b"5000000001\t15\t1\t0\t4\t512\n"
            path.write_bytes(ALLOCATING_INGRESS_HEADER + first + b"5000000002\t20\t2\t0\t3\t192\n")
            report = ingress_samples(path, observation)
            self.assertEqual((report["allocation_requests"], report["allocated_bytes"]), (7, 704))
            path.write_bytes(ALLOCATING_INGRESS_HEADER + first + b"5000000002\t20\t2\t0\t0\t192\n")
            with self.assertRaisesRegex(ValueError, "Invalid actual allocator counters"):
                ingress_samples(path, observation)
            path.write_bytes(SCANNED_INGRESS_HEADER + b"5000000000\t10\t2\t1\t2\t64\t3\t3\t12\n")
            report = ingress_samples(path, observation)
            self.assertEqual((report["coverage_checks"], report["coverage_dispositions"],
                              report["point_key_copy_bytes"]), (3, 3, 12))
            path.write_bytes(SCANNED_INGRESS_HEADER + b"5000000000\t10\t2\t1\t2\t64\t2\t3\t12\n")
            with self.assertRaisesRegex(ValueError, "Actual coverage visits disagree"):
                ingress_samples(path, observation)


    def test_collector_window_requires_complete_monotonic_series(self):
        def metrics(success, failed, timeout):
            results = zip(("success", "failed", "timeout"), (success, failed, timeout), strict=True)
            return "".join(
                'ng_gateway_southward_collect_cycle_seconds_count{driver="modbus",'
                f'channel_id="7",result="{result}"}} {count}\n'
                for result, count in results
            )

        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            (directory / "start.prom").write_text(metrics(8, 3, 2))
            end = directory / "end.prom"
            end.write_text(metrics(18, 3, 2))
            observed = collector_window(directory, {7})
            self.assertEqual({name: observed[name] for name in ("success", "failed", "timeout")},
                             {"success": 10, "failed": 0, "timeout": 0})
            for counts in (metrics(18, 4, 2), metrics(18, 3, 3), metrics(7, 3, 2)):
                with self.subTest(counts=counts):
                    end.write_text(counts)
                    with self.assertRaisesRegex(ValueError, "collectors failed, timed out, stalled, or reset"):
                        collector_window(directory, {7})
            end.write_text(metrics(18, 3, 2).splitlines()[0] + "\n")
            with self.assertRaisesRegex(ValueError, "Missing collection cycle series"):
                collector_window(directory, {7})

    def test_ingress_observation_requires_the_original_batch_sequence(self):
        with tempfile.TemporaryDirectory() as temporary:
            trace = Path(temporary) / "ingress.tsv"
            observation = PERFORMANCE_CONTRACT["observation"]
            row = b"5000000000\t105\t10\t0\t2\t64\t10\t10\t12\n"
            trace.write_bytes(IDENTIFIED_INGRESS_HEADER + b"1\t" + row + b"2\t" + row)
            self.assertEqual(ingress_samples(trace, observation)["committed_batch_ids"], [1, 2])
            for incorrect in (b"1\t", b"02\t", b"3\t"):
                with self.subTest(incorrect=incorrect):
                    trace.write_bytes(IDENTIFIED_INGRESS_HEADER + b"1\t" + row + incorrect + row)
                    with self.assertRaisesRegex(ValueError, "Ingress batch identity differs"):
                        ingress_samples(trace, observation)

    def test_mapped_json_requires_the_actual_delivery_for_each_encoder_result(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            codec, allocations, a, b = (directory / name for name in ("codec.tsv", "allocations.tsv",
                                                                      "a.jsonl", "b.jsonl"))
            raw_encoder, raw_allocations, rows = [], [], {"a": [], "b": []}
            coordinates = (("a", 0, 1), ("a", 200, 1), ("a", 6_000_000_000, 2),
                           ("a", 25_100_000_000, 3), ("b", 26_000_000_000, 4))
            for sequence, (route, start, stamp) in enumerate(coordinates):
                retiring = sequence == 3
                source = 2 if retiring else sequence
                sample = {"pointId": 1, "pointKey": "p1-0-0", "value": 0,
                          "receivedTime": f"2026-12-01T00:00:00.{source:06d}Z", "origin": {"configEpoch": 3},
                          "updateKind": "freshness" if retiring else "observation",
                          "freshness": "recovering" if retiring else "current",
                          "dataTime": {"origin": "gatewayStateChanged" if retiring else "gatewayReceived",
                                       "time": f"2026-12-01T00:00:00.{stamp * 1000:06d}Z"}}
                stamp += 1_796_083_200_000
                line = json.dumps({
                    "sampleContract": "boot",
                    "mapped": {"batchTime": stamp, "points": 1, "registers": [0], "revision": route},
                    "samples": {"kind": "telemetry", "values": [sample]},
                })
                rows[route].append(line)
                raw_encoder.append(f"1\t{sequence}\t1\t1\t1\t8\t20\t{len(line)}\n")
                raw_allocations.append(f"1\t{sequence}\t1\t{start}\t30\t2\t18\t1\t{route}\t{stamp}\n")
            codec.write_text("".join(raw_encoder))
            allocations.write_text("".join(raw_allocations))
            a.write_text("\n".join(rows["a"]) + "\n")
            b.write_text("\n".join(rows["b"]) + "\n")
            actual = mapped_round(codec, allocations, {"a": a, "b": b}, 1, 1, 1)
            self.assertEqual(actual["accepted_points"], 1)
            self.assertEqual(actual["physical_records"], {"a": 3, "b": 1})
            wrong_retirement = rows["a"][-1].replace(".000002Z", ".000003Z")
            a.write_text("\n".join([*rows["a"][:-1], wrong_retirement]) + "\n")
            with self.assertRaisesRegex(ValueError, "does not preserve its latest physical observation"):
                mapped_round(codec, allocations, {"a": a, "b": b}, 1, 1, 1, complete_peer_scans=4)
            newer = mapped_round(codec, allocations, {"a": a, "b": b}, 1, 1, 1, complete_peer_scans=5)
            self.assertEqual(newer["newer_retained_observations"], 1)
            a.write_text("\n".join(rows["a"][1:]) + "\n")
            with self.assertRaisesRegex(ValueError, "A mapped delivery lost its encoder identity"):
                mapped_round(codec, allocations, {"a": a, "b": b}, 1, 1, 1)

    def test_mapped_json_requires_modbus_coverage_of_every_observed_register(self):
        with tempfile.TemporaryDirectory() as temporary:
            trace = Path(temporary) / "modbus.jsonl"
            frames = [{"mode": "tcp", "library": "3.2.0"},
                      {"function": 3, "address": 0, "quantityOrValue": 125, "reads": 1},
                      {"function": 3, "address": 125, "quantityOrValue": 1, "reads": 2},
                      {"active": 0, "writes": 0, "reads": 2}]
            trace.write_text("".join(json.dumps(frame) + "\n" for frame in frames))
            self.assertEqual(physical_coverage(trace, 126, 1),
                             {"reads": 2, "complete_scans": 1, "physical_observations": 1})
            frames[2]["address"] = 124
            trace.write_text("".join(json.dumps(frame) + "\n" for frame in frames))
            with self.assertRaisesRegex(ValueError, "0 complete scans for 1 physical observations"):
                physical_coverage(trace, 126, 1)

    def test_fanout_counts_common_acknowledgements(self):
        stimuli = {9: 0, 8: 6_000_000_000, 7: 6_100_000_000, 6: 6_200_000_000,
                   5: 25_200_000_000, 4: 25_300_000_000}
        sample_sets = [(9, 8, 6, 5), (9, 8, 7, 6, 5, 4)]
        attempts, brokers = [], []
        for lane, values in enumerate(sample_sets):
            attempts.append([{
                "attempt": f"{lane}-{value}", "device": 1, "value": value, "kind": "observation",
                "submitted_ns": stimuli[value], "completed_ns": stimuli[value] + 150_000_000,
                "submitted_counts": (1, 0, 0), "completed_counts": (0, 0, 0),
            } for value in values])
            brokers.append({(value, "observation"): {
                "payload_sha256": str(value), "encoded_bytes": 1, "ack_ns": 2, "sent_ns": 1,
            } for value in values})
        report = delivery_rows(attempts, brokers, stimuli, 1, 5, 20, 0)
        self.assertEqual(report["accepted_points"], 2)
        self.assertEqual([row["accepted"] for row in report["destinations"]], [2, 3])
        self.assertEqual(report["destinations"][0]["omitted_input_values"], [7])
        self.assertEqual(report["post_window_confirmed_input"], 5)
        self.assertEqual([row["last_acknowledged_input"] for row in report["destinations"]], [5, 4])
        without_checkpoint = {key: row for key, row in brokers[1].items() if key[0] != 5}
        checkpoint_attempts = [attempts[0], [row for row in attempts[1] if row["value"] != 5]]
        with self.assertRaisesRegex(ValueError, "did not confirm a shared physical observation"):
            delivery_rows(checkpoint_attempts, [brokers[0], without_checkpoint], stimuli, 1, 5, 20, 0)
        brokers[1][6, "observation"]["payload_sha256"] = "different"
        with self.assertRaisesRegex(ValueError, "Identical physical batches encoded differently"):
            delivery_rows(attempts, brokers, stimuli, 1, 5, 20, 0)
        brokers[1][6, "observation"]["payload_sha256"] = "6"
        attempts[0][1]["completed_ns"] = 6_050_000_000
        with self.assertRaisesRegex(ValueError, "No occupied attempt accounts for omitted input 7"):
            delivery_rows(attempts, brokers, stimuli, 1, 5, 20, 0)


class PublicSdkRelease(unittest.TestCase):
    def test_publication_resumes_at_the_first_missing_archive_and_rejects_collisions(self):
        with tempfile.TemporaryDirectory() as temporary:
            checkout = Path(temporary)
            archive = checkout / "sdk.oci.tar"
            archive.write_bytes(b"reviewed OCI graph")
            args = SimpleNamespace(checkout=checkout, oci_archive=archive, staged_receipt=archive, oras="oras", verify_only=False)
            checksums = {name: sha256(name.encode()).hexdigest() for name in PACKAGES}
            staged = {"commit": "a" * 40, "ui_commit": "b" * 40, "local_archive_sha256": digest(archive)}
            index = "sha256:" + digest(archive)
            children = {"linux/amd64": "sha256:" + "c" * 64, "linux/arm64": "sha256:" + "d" * 64}
            registry = {PACKAGES[0]: checksums[PACKAGES[0]]}
            oci = set()
            uploaded = []

            def indexed(name, _version):
                return {"cksum": registry[name], "yanked": False} if name in registry else None

            def command(_out, _name, _cwd, argv, **_options):
                if argv[0] == "oras":
                    oci.add(index)
                    uploaded.append("OCI")
                elif argv[1] == "package":
                    package = Path(argv[argv.index("--target-dir") + 1]) / "package"
                    package.mkdir(parents=True)
                    (package / f"{argv[-1]}-{publish_sdk.VERSION}.crate").write_bytes(argv[-1].encode())
                elif argv[1] == "publish" and "--dry-run" not in argv:
                    registry[argv[-1]] = checksums[argv[-1]]
                    uploaded.append(argv[-1])

            def attempt(name):
                out = checkout / name
                out.mkdir()
                publish_sdk.publish(args, out)

            with (patch.object(publish_sdk, "staged_inputs", return_value=(staged, checksums, index, children)),
                  patch.object(publish_sdk, "check_remote", return_value=staged["commit"]),
                  patch.object(publish_sdk, "indexed_version", side_effect=indexed),
                  patch.object(publish_sdk, "tag_published", side_effect=lambda tag, expected: expected in oci),
                  patch.object(publish_sdk, "frozen_commit", return_value=staged["commit"]),
                  patch.object(publish_sdk, "public_manifests", return_value=(children, {}, "", "")),
                  patch.object(publish_sdk, "recorded", side_effect=command)):
                attempt("interrupted-after-first-crate")
                self.assertEqual(uploaded, [*PACKAGES[1:], "OCI"])
                uploaded.clear()
                attempt("already-complete")
                self.assertEqual(uploaded, [])
                args.verify_only = True
                attempt("read-only-complete")
                self.assertEqual(uploaded, [])
                del registry[PACKAGES[-1]]
                with self.assertRaisesRegex(ValueError, "Public verification requires"):
                    attempt("read-only-missing")
                self.assertEqual(uploaded, [])
                args.verify_only = False
                registry[PACKAGES[-1]] = "0" * 64
                with self.assertRaisesRegex(ValueError, "another checksum"):
                    attempt("conflicting-version")
                self.assertEqual(uploaded, [])

    def test_current_staging_refuses_duplicate_public_packages_and_old_renamed_dev_edges(self):
        entries = [{"name": name, "id": f"workspace-{name}", "version": STAGED_SDK_VERSION,
                    "source": None, "manifest_path": str(ROOT / name / "Cargo.toml"), "dependencies": []}
                   for name in PACKAGES]
        metadata = {"packages": entries, "workspace_members": [p["id"] for p in entries],
                    "resolve": {"nodes": [{"id": p["id"]} for p in entries]}}
        verify_workspace_graph(metadata)
        entries.append({**entries[0], "id": "registry-old", "version": "0.2.0", "source": "registry"})
        with self.assertRaisesRegex(ValueError, "exactly one"):
            verify_workspace_graph(metadata)
        entries.pop()
        entries[0]["dependencies"].append({"name": "ng-gateway-sdk", "rename": "local_sdk", "kind": "dev",
                                           "req": "=0.2.0"})
        with self.assertRaisesRegex(ValueError, "exact released dependency"):
            verify_workspace_graph(metadata)

    def test_only_the_reviewed_configuration_edit_can_change_the_frozen_tree(self):
        """Compare real Git trees and index changes without reading any deployment secrets."""
        before = "8e7729f3f15c77ec6aebe288a1b14678d5ae294b"
        after = "5b82f9c40abd46a9d31d9e5d1a01c5910f5af9b3"
        with tempfile.TemporaryDirectory() as temporary:
            checkout = Path(temporary)

            def git(*args):
                return subprocess.check_output(["git", *args], cwd=checkout, timeout=15, text=True).strip()

            def configuration_tree(blob, mode="100644"):
                git("update-index", "--add", "--cacheinfo", f"{mode},{blob},{LOCAL_CONFIGURATION}")
                # This sparse checkout needs only the reviewed object IDs.
                git("update-index", "--skip-worktree", LOCAL_CONFIGURATION)
                return git("write-tree", "--missing-ok")

            git("init", "--quiet", "--object-format=sha1")
            original = configuration_tree(before)
            changed = configuration_tree(after)
            verify_input_changes(original, original, checkout)
            verify_input_changes(original, changed, checkout)
            for old, new in (
                (changed, original), (configuration_tree("1" * 40), changed),
                (original, configuration_tree("2" * 40)), (original, configuration_tree(after, "100755")),
            ):
                with self.subTest(old=old, new=new), self.assertRaisesRegex(ValueError, "deploy/env/.env"):
                    verify_input_changes(old, new, checkout)
            git("update-index", "--force-remove", LOCAL_CONFIGURATION)
            deleted = git("write-tree")
            for old, new in ((original, deleted), (deleted, changed)):
                with self.subTest(old=old, new=new), self.assertRaisesRegex(ValueError, "deploy/env/.env"):
                    verify_input_changes(old, new, checkout)

            configuration_tree(after)
            local = checkout / LOCAL_CONFIGURATION
            local.parent.mkdir(parents=True)
            local.write_text("local fixture only\n")
            verify_input_changes(original, changed, checkout)
            self.assertEqual(local.read_text(), "local fixture only\n")
            product = checkout / "product.rs"
            product.write_text("changed product\n")
            with self.assertRaisesRegex(ValueError, "product.rs"):
                verify_input_changes(original, changed, checkout)
            git("add", "--", "product.rs")
            staged = git("write-tree", "--missing-ok")
            product.unlink()
            for new in (changed, staged):
                with self.subTest(new=new), self.assertRaisesRegex(ValueError, "product.rs"):
                    verify_input_changes(original, new, checkout)

    def test_both_architectures_require_their_own_budget_and_installation_outcomes(self):
        index = "sha256:" + "1" * 64
        builds, runs, children = {}, [], {}
        identifier = iter("123456")
        for arch in ("amd64", "arm64"):
            platform = "linux/" + arch
            children[platform] = "sha256:" + sha256(arch.encode()).hexdigest()
            modules = {}
            for role in ("budget", "southward", "northward"):
                modules[role] = {"module_sha256": next(identifier) * 64, "lock_sha256": "b" * 64,
                                 "inputs": {}, "serde": {}, "staged": True}
            modules["southward"]["admission_sha256"] = "f" * 64
            modules["budget"]["budget"] = {
                "source_sha256": digest(ROOT / "ng-gateway-xtask/tests/fixtures/peers/budget_host.c"),
                "header_sha256": digest(ROOT / "ng-gateway-sdk" / ABI_HEADER), "host_sha256": "c" * 64,
                "trace": {"observed": 2169, "charged": 2169, "released": 2169,
                          "retained": 1, "dropped": 1, "limited": 3, "retired": 4},
            }
            builds[arch] = modules
            runs.append({
                "platform": platform, "image_config": children[platform], "host_sha256": "a" * 64,
                "host_run_id": "d" * 64, "rollback_run_id": "e" * 64, "installation_sha256": "f" * 64,
                "installed": {k: modules[k]["module_sha256"] for k in ("southward", "northward")},
                "samples": [1, 2, 1], "physical_writes": 1, "broker_acknowledged": True,
                "driver_duplicate_refused": True, "driver_reference_observed": True,
                "same_sqlite": True, "operation_id": "96c9f1d9-88d6-4021-b26a-47b2056bcb90",
                "same_operation_on_replay": True, "restore_matched_installation": True,
            })
        def verify(payload, observations):
            return qualified_consumers(payload, observations, index, children, staged=True)
        rows = verify(builds, runs)
        self.assertEqual(len(rows), 6)
        self.assertTrue(all("host_run_id" not in row and set(row["cases"]) == {"build", "cross_image_storage"}
                            for row in rows if row["role"] == "budget"))
        for attr, value in (("samples", [1, 0, 1]), ("physical_writes", 2), ("broker_acknowledged", False),
                            ("same_sqlite", False), ("same_operation_on_replay", False),
                            ("restore_matched_installation", False), ("platform", "linux/arm64")):
            with self.subTest(attr=attr), self.assertRaises(ValueError):
                verify(builds, [{**runs[0], attr: value}, runs[1]])
        for fault in ("missing", "leak", "admission", "substitution"):
            changed = copy.deepcopy(builds)
            if fault == "missing":
                del changed["arm64"]["budget"]
            elif fault == "admission":
                del changed["amd64"]["southward"]["admission_sha256"]
            elif fault == "leak":
                changed["amd64"]["budget"]["budget"]["trace"]["released"] -= 1
            else:
                changed["amd64"]["northward"]["module_sha256"] = "9" * 64
            with self.subTest(fault=fault), self.assertRaises(ValueError):
                verify(changed, runs)

    def test_release_rejects_stale_staging_contract_before_remote_writes(self):
        self.assertEqual(contract(ROOT), (VERSION, ABI_MAJOR, ABI_HEADER))
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "staged.json"
            args = SimpleNamespace(staged_receipt=path, checkout=ROOT)
            for version, abi in [(VERSION, ABI_MAJOR - 1), ("0.2.0", ABI_MAJOR)]:
                path.write_text(json.dumps({"scope": "local_staging", "sdk": version, "abi": abi}))
                with patch("release.publish_sdk.frozen_commit") as check, self.assertRaisesRegex(ValueError, "staging receipt"):
                    publish_sdk.staged_inputs(args)
                check.assert_not_called()
            path.write_text(json.dumps({"scope": "local_staging", "sdk": VERSION, "abi": ABI_MAJOR,
                                        "commit": "a" * 40, "ui_commit": "b" * 40}))
            with patch("release.publish_sdk.frozen_commit", return_value="c" * 40), self.assertRaisesRegex(ValueError, "same main"):
                publish_sdk.staged_inputs(args)

    def test_each_public_linux_config_is_bound_to_the_frozen_checkout(self):
        commit = "a" * 40

        def check_index(arm_revision, damage_config=False, expected_ui=None, arm_ui=None, arm_version=VERSION):
            responses = {}

            def record(kind, data):
                encoded = json.dumps(data).encode()
                identity = "sha256:" + sha256(encoded).hexdigest()
                responses[kind, identity] = ({"Docker-Content-Digest": identity}, encoded)
                return {"digest": identity, "size": len(encoded)}

            children = []
            for arch, revision in (("amd64", commit), ("arm64", arm_revision)):
                platform = {"os": "linux", "architecture": arch}
                labels = {} if revision is None else {REVISION_LABEL: revision}
                labels[VERSION_LABEL] = VERSION if arch == "amd64" else arm_version
                if expected_ui is not None:
                    labels[UI_GITLINK_LABEL] = expected_ui if arch == "amd64" else arm_ui
                config = record("blobs", {**platform, "config": {"Labels": labels}})
                if arch == "arm64" and damage_config:
                    headers, raw = responses["blobs", config["digest"]]
                    responses["blobs", config["digest"]] = (headers, raw + b" ")
                child = record("manifests", {"config": config, "layers": []})
                children.append({**child, "platform": platform})
            index = record("manifests", {"manifests": children})["digest"]
            responses["manifests", TAG] = responses["manifests", index]

            def read(url, headers=None):
                if "/token?" in url:
                    return {}, b'{"token":"fixture"}'
                self.assertEqual(headers["Authorization"], "Bearer fixture")
                kind, value = url.rsplit("/", 2)[1:]
                return responses[kind, value]

            with patch("release.public_release.request", side_effect=read):
                return public_manifests(index, commit, ui_commit=expected_ui)[0]

        self.assertEqual(set(check_index(commit)), {"linux/amd64", "linux/arm64"})
        for revision in (None, "b" * 40):
            with self.subTest(revision=revision), self.assertRaisesRegex(ValueError, "linux/arm64.*revision"):
                check_index(revision)
        with self.assertRaisesRegex(ValueError, "linux/arm64.*configuration bytes"):
            check_index(commit, damage_config=True)
        with self.assertRaisesRegex(ValueError, "linux/arm64.*wrong version"):
            check_index(commit, arm_version="0.3.0")
        ui = "c" * 40
        self.assertEqual(set(check_index(commit, expected_ui=ui, arm_ui=ui)), {"linux/amd64", "linux/arm64"})
        with self.assertRaisesRegex(ValueError, "linux/arm64.*UI gitlink"):
            check_index(commit, expected_ui=ui, arm_ui="d" * 40)

    def test_cargo_vcs_marker_also_requires_matching_source_bytes(self):
        commit = "a" * 40
        sources = {}
        members = {}
        for name in PACKAGES:
            manifest = f'[package]\nname = "{name}"\nversion = "{VERSION}"\n'.encode()
            files = {"Cargo.toml.orig": manifest, "src/lib.rs": b"pub fn original() {}\n"}
            if name == "ng-gateway-sdk":
                files.update({"boot-contract": b"boot\n", ABI_HEADER: b"/* fixture */\n"})
            sources.update({f"{name}/{path.removesuffix('.orig')}": sha256(data).hexdigest()
                            for path, data in files.items()})
            marker = {"git": {"sha1": commit}, "path_in_vcs": name}
            members[name] = {**files, ".cargo_vcs_info.json": json.dumps(marker).encode()}

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)

            def pack(name):
                versioned = f"{name}-{VERSION}"
                path = root / f"{versioned}.crate"
                with tarfile.open(path, "w:gz") as archive:
                    for relative, data in members[name].items():
                        member = tarfile.TarInfo(f"{versioned}/{relative}")
                        member.size = len(data)
                        archive.addfile(member, io.BytesIO(data))
                return digest(path)

            checksums = {name: pack(name) for name in PACKAGES}
            removed = "ng-gateway-sdk/src/removed.rs"
            self.assertEqual(package_checksums(root, commit, {**sources, removed: None}), checksums)
            with self.assertRaisesRegex(ValueError, "Missing packaged source"):
                package_checksums(root, commit, {**sources, removed: "f" * 64})
            members["ng-gateway-sdk"]["src/removed.rs"] = b"pub fn stale() {}"
            pack("ng-gateway-sdk")
            with self.assertRaisesRegex(ValueError, "removed.rs"):
                package_checksums(root, commit, {**sources, removed: None})
            del members["ng-gateway-sdk"]["src/removed.rs"]
            checksums["ng-gateway-sdk"] = pack("ng-gateway-sdk")
            self.assertEqual(package_checksums(root, commit, sources), checksums)
            members["ng-gateway-models"]["src/lib.rs"] = b"pub fn different() {}\n"
            pack("ng-gateway-models")
            with self.assertRaisesRegex(ValueError, "ng-gateway-models/src/lib.rs"):
                package_checksums(root, commit, sources)
            members["ng-gateway-models"]["src/lib.rs"] = b"pub fn original() {}\n"
            pack("ng-gateway-models")
            del members["ng-gateway-sdk"][ABI_HEADER]
            pack("ng-gateway-sdk")
            with self.assertRaisesRegex(ValueError, "Missing original sources in ng-gateway-sdk"):
                package_checksums(root, commit, sources)


class ExecutionPolicy(unittest.TestCase):
    """Exercise current process ownership using only writable temporary files."""

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.target = self.root / "verification-target"
        self.target.mkdir()

    def test_active_pair_uses_actual_retirement_with_a_backward_wall_clock(self):
        command = [sys.executable, "-B", "-c", "print('physical fixture finished')"]
        before = self.root / "before"
        after = self.root / "after"
        before.mkdir()
        after.mkdir()
        calendar = datetime(2026, 12, 4, tzinfo=UTC)
        with patch("execution.datetime") as wall_clock:
            wall_clock.now.side_effect = [calendar, calendar - timedelta(milliseconds=1)]
            first = execute(command, before, self.target, 10)
            second = execute(command, after, self.target, 10)
        for directory, receipt in ((before, first), (after, second)):
            self.assertEqual(receipt["exit_code"], 0)
            self.assertEqual(receipt["unretired_group_members_after_leader_exit"], [])
            self.assertEqual((directory / "command.log").read_text(), "physical fixture finished\n")
        end = ordered_measurement_end(first, None)
        self.assertLessEqual(end, second["monotonic_ns"]["start"])
        self.assertEqual(ordered_measurement_end(second, end), second["monotonic_ns"]["end"])
        legacy = [{key: value for key, value in owner.items() if key != "monotonic_ns"}
                  for owner in (first, second)]
        with self.assertRaisesRegex(ValueError, "runs overlap"):
            ordered_measurement_end(legacy[1], ordered_measurement_end(legacy[0], None))

    def test_pair_order_rejects_an_actual_overlap_and_bad_monotonic_evidence(self):
        first = {"monotonic_ns": {"start": 0, "end": 10}, "elapsed_seconds": 10 / 1_000_000_000}
        initial_end = ordered_measurement_end(first, None)
        invalid = (
            ({"monotonic_ns": {"start": 9, "end": 19}, "elapsed_seconds": first["elapsed_seconds"]},
             "runs overlap"),
            ({"monotonic_ns": {"start": 10}, "elapsed_seconds": first["elapsed_seconds"]},
             "run interval"),
            ({"monotonic_ns": {"start": 10, "end": 20}, "elapsed_seconds": 2},
             "bounds or duration"),
            ({"at_utc": datetime(2026, 12, 4, tzinfo=UTC).isoformat(), "elapsed_seconds": 1},
             "different recorded clocks"),
        )
        for terminal, message in invalid:
            with self.subTest(message=message), self.assertRaisesRegex(ValueError, message):
                ordered_measurement_end(terminal, initial_end)

    def test_legacy_windows_keep_the_original_wall_time_replay(self):
        first = {"at_utc": "2026-12-04T00:00:00+00:00", "elapsed_seconds": 2}
        second = {"at_utc": "2026-12-04T00:00:02+00:00", "elapsed_seconds": 1}
        first_end = ordered_measurement_end(first, None)
        self.assertEqual(ordered_measurement_end(second, first_end),
                         datetime(2026, 12, 4, 0, 0, 3, tzinfo=UTC))
        second["at_utc"] = "2026-12-04T00:00:01+00:00"
        with self.assertRaisesRegex(ValueError, "runs overlap"):
            ordered_measurement_end(second, first_end)

    def test_local_cold_warm_and_shared_workers_run_at_zero_reported_bytes(self):
        script = self.root / "worker.py"
        script.write_text("from pathlib import Path\nimport sys\nPath(sys.argv[2], 'writable').touch()\n")
        for mode in ("cold", "warm", "shared"):
            with self.subTest(mode=mode):
                if mode == "warm":
                    (self.target / "release/deps").mkdir(parents=True)
                environment = {"CARGO_TARGET_DIR": str(self.target), WORKER_ROOT_ENV: str(self.target / "capture")}
                if mode == "shared":
                    environment[RECEIPT_ENV] = str(self.root / "fixture-receipt.json")
                with (patch("execution.ROOT", self.root), patch("execution.hosted_temp", return_value=None),
                      patch("execution.shutil.disk_usage", return_value=SimpleNamespace(free=0)),
                      patch.dict("os.environ", environment)):
                    code, output = run_verifier(script, mode, timeout=10)
                self.assertEqual(code, 0)
                self.assertTrue((output / "writable").is_file())
                self.assertEqual(read_json(output / "terminal.json")["minimum_free_bytes"], 0)

    def test_direct_worker_prints_actual_failure_and_retires_scratch(self):
        script = self.root / "worker.py"
        script.write_text('print("configured fixture failed")\nraise SystemExit(7)\n')
        stdout = io.StringIO()
        with (patch("execution.ROOT", self.root), patch("execution.hosted_temp", return_value=None),
              patch.dict("os.environ", {"CARGO_TARGET_DIR": str(self.target), WORKER_ROOT_ENV: ""}),
              redirect_stdout(stdout)):
            self.assertEqual(run_verifier(script, "configuration", timeout=10), (1, None))
        result = json.loads(stdout.getvalue())
        self.assertEqual((result["state"], result["exit_code"], result["diagnostic"]),
                         ("FAILED", 7, "configured fixture failed"))
        self.assertFalse(list(self.target.iterdir()))

    def test_low_water_and_probe_errors_leave_the_child_outcome_intact(self):
        command = [sys.executable, "-B", "-c", "import time; time.sleep(0.08); print('completed')"]
        for label, observations in (("zero", [SimpleNamespace(free=10**12), SimpleNamespace(free=0)]),
                                    ("unknown", [OSError(errno.EIO, "unavailable")])):
            with self.subTest(observation=label):
                output = self.root / label
                output.mkdir()
                with (patch("execution.POLL_SECONDS", 0.02),
                      patch("execution.shutil.disk_usage", side_effect=[*observations[:-1], *([observations[-1]] * 10)])):
                    receipt = execute(command, output, self.target, 10, separate_stderr=True)
                self.assertEqual(receipt["state"], "PASSED")
                self.assertEqual(receipt["exit_code"], 0)
                self.assertIsNone(receipt["environment_stop"])
                self.assertEqual(receipt["minimum_free_bytes"], 0 if label == "zero" else None)
                self.assertEqual((output / "command.log").read_text(), "completed\n")

    def test_actual_child_errno_is_retained_and_timeout_still_retires_process(self):
        with patch("execution.shutil.disk_usage", return_value=SimpleNamespace(free=0)):
            for number in (errno.ENOSPC, errno.EDQUOT):
                with self.subTest(errno=number):
                    output = self.root / str(number)
                    output.mkdir()
                    fixture = "import os,sys; code=int(sys.argv[1]); raise OSError(code,os.strerror(code))"
                    receipt = execute([sys.executable, "-B", "-c", fixture, str(number)],
                                      output, self.target, 10, separate_stderr=True)
                    self.assertEqual(receipt["state"], "FAILED")
                    self.assertEqual(receipt["exit_code"], 1)
                    self.assertIsNone(receipt["environment_stop"])
                    self.assertIn(f"[Errno {number}]", (output / "command.stderr").read_text())
            output = self.root / "timeout"
            output.mkdir()
            with patch("execution.POLL_SECONDS", 0.02):
                receipt = execute([sys.executable, "-B", "-c", "import time; time.sleep(10)"], output, self.target, 0.05)
            self.assertEqual(receipt["environment_stop"], "ENVIRONMENT_DECLARED_OPERATION_TIMEOUT")
            self.assertEqual(receipt["exit_code"], -signal.SIGTERM)

    def test_release_timeout_retires_the_native_compiler_and_keeps_cargo_logs(self):
        native = (
            "import fcntl, sys, time\n"
            "with open(sys.argv[1], 'xb') as lock:\n"
            "    fcntl.flock(lock, fcntl.LOCK_EX)\n"
            "    print('native compiler running', flush=True)\n"
            "    print('compiler diagnostic', file=sys.stderr, flush=True)\n"
            "    time.sleep(30)\n"
        )
        leader = (
            "import subprocess, sys, time\n"
            "subprocess.Popen([sys.executable, '-B', '-c', sys.argv[1], sys.argv[2]])\n"
            "time.sleep(30)\n"
        )
        owned_lock = self.root / "native-compiler.lock"
        receipt = execute(
            [sys.executable, "-B", "-c", leader, native, str(owned_lock)],
            self.root, self.target, 2, separate_stderr=True, log_name="cargo-artifacts.stdout",
        )
        self.assertEqual(receipt["state"], "ENVIRONMENT_STOP")
        self.assertEqual(receipt["environment_stop"], "ENVIRONMENT_DECLARED_OPERATION_TIMEOUT")
        self.assertEqual(receipt["exit_code"], -signal.SIGTERM)
        self.assertIsNone(receipt["runner_error"])
        self.assertEqual((self.root / "cargo-artifacts.stdout").read_text(), "native compiler running\n")
        self.assertEqual((self.root / "cargo-artifacts.stderr").read_text(), "compiler diagnostic\n")
        with owned_lock.open("r+b") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)

    def test_worker_retains_busy_target_gate(self):
        release = self.target / "release"
        release.mkdir()
        with ((release / ".cargo-artifact-lock").open("xb") as lock,
              patch("execution.ROOT", self.root), patch("execution.hosted_temp", return_value=None),
              patch.dict("os.environ", {"CARGO_TARGET_DIR": str(self.target)})):
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            with self.assertRaises(BlockingIOError):
                run_verifier(self.root / "must-not-start.py", "busy", timeout=10)


if __name__ == "__main__":
    unittest.main()
