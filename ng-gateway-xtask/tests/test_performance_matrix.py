"""Regression cases for the collection/delivery measurement inventory (never performance evidence)."""
import json
from copy import deepcopy
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "verification"))
from evidence import evaluate
from performance.observe_dirty import (
    BASELINE_COLLECTOR_RESAMPLES, baseline_method, coordinate, make_observations, plan_for, shapes, verify_baseline_method,
)
from performance.observe_zero_rules import (
    BENCHMARK, REFERENCE_SHUTDOWN_ERROR, REFERENCE_SHUTDOWN_KEY, REGISTRY, artifact,
    baseline_build_environment, compare_scales, original_shutdown_failure, verify_baseline_storage,
)
from performance.stage_observer import CANCELLATION_REPAIR_FILES, baseline_sources
from performance.observe_mapped_json import verify_last_scans
from performance.matrix import measure_host, measured_round
from performance.verify_delivery import PROFILERS


STATE = "p50_ns p95_ns p99_ns max_ns ops_per_sec retained_bytes_peak post_drop_leak_bytes"
DIRTY = STATE + " iterations cow_copied_bytes_max words_scanned_per_drain"
STATE_COORDINATES = {
    **{("fixed_1_dirty_scale_devices", n, 64, 1, None): DIRTY + " retained_bytes_steady"
       for n in (100, 1000, 10000, 50000, 100000)},
    **{("fixed_1_dirty_scale_points", 1, n, 1, None): DIRTY + " retained_bytes_steady"
       for n in (64, 1024, 16384, 100000)},
    **{(name, 1, 1000, n, None): DIRTY for name, n in
       (("sparse_update", 1), ("full_page_update", 64), ("full_channel_update", 1000))},
    ("long_payload_and_old_reader", None, None, None, 32768): STATE + " iterations",
    ("config_churn_concurrent_readers", None, None, None, None):
        STATE + " reloads concurrent_reads torn_reads",
}


FANOUT = ("sinks updates batches_built total_deliveries shared_arc_ptr_verified route_lookup_p50_ns "
          "route_lookup_p99_ns batch_build_p50_ns batch_build_p99_ns fanout_p50_ns fanout_p95_ns "
          "fanout_p99_ns ops_per_sec peak_retained_bytes post_drop_leak_bytes")
SLOW = ("sinks healthy_sinks healthy_deliveries healthy_expected healthy_blocked_events healthy_p50_ns "
        "healthy_p99_ns ops_per_sec degraded_retry_timers_max degraded_retry_timers_bound")
ENCODE = ("samples compile_count template_p99_ns encode_p50_ns encode_p95_ns encode_p99_ns ops_per_sec "
          "output_bytes throughput_mb_per_sec peak_retained_bytes post_drop_leak_bytes")
WS = ("subscribers serializations_total serializations_per_tick tick_p50_ns tick_p95_ns tick_p99_ns "
      "ops_per_sec post_drop_leak_bytes")
DELIVERY_COORDINATES = {
    **{("northward", f"sink_fanout_{n}"): FANOUT for n in (1, 4, 16)},
    **{("northward", f"slow_sink_isolation_{n}"): SLOW for n in (4, 16)},
    ("northward", "group_fair_and_retry_index"):
        "small_devices_before_large_finishes retry_timers_active retry_due_probe_p50_ns retry_due_probe_p99_ns ops_per_sec",
    ("northward", "route_churn_and_fencing"):
        "churn_ops concurrent_reads torn_reads obsolete_acks_rejected ops_per_sec post_drop_leak_bytes",
    ("northward", "observation_multi_version_delta"):
        "unchanged_p50_ns unchanged_p99_ns delta_2pt_p50_ns delta_2pt_p99_ns delta_emitted_points "
        "snapshot_fallback_triggered post_drop_leak_bytes",
    ("codec", "d2_borrowed_vs_owned_1000"):
        "samples wire_bytes owned_p50_ns owned_p99_ns borrowed_p50_ns borrowed_p99_ns speedup json_byte_identical "
        "iterations owned_allocations owned_allocated_bytes borrowed_allocations borrowed_allocated_bytes",
    **{("codec", f"compiled_{name}"): ENCODE for name in
       ("envelope_json_64", "kv_64", "timeseries_rows_64", "mapped_json_64", "mapped_json_256")},
    **{("ws", f"ws_{shape}_{n}"): WS + " points ticks cache_hits_total body_bytes peak_retained_bytes"
       for shape in ("sparse_delta", "full_snapshot") for n in (0, 1, 32, 128)},
    ("ws", "ws_policy_churn_128"): WS + " distinct_projections policy_rotations",
}


FROZEN_SCHEMA = (json.loads((Path(__file__).resolve().parents[1] /
                            "verification/performance/archive/observer-protocol.json").read_bytes())["preparation_schema"] + "\n").encode()
NATIVE_SCHEMA = b"ng-gateway.foundation.collection-prepare.v2\n"
FROZEN_COLUMNS = (
    b"event\tphase\tpreparation_id\tconfig_epoch\tsession_epoch\tattempt\tstarted_ns\tfinished_ns\toutcome"
    b"\thost_allocations\thost_allocated_bytes\timage_allocations\timage_allocated_bytes\tcallbacks\n"
)
NATIVE_COLUMNS = FROZEN_COLUMNS.removesuffix(b"\n") + b"\tcallback_ordinal\n"


class PerformanceMatrix(unittest.TestCase):
    def test_sdk_mapping_needs_one_measurement_per_stage_and_iteration(self):
        header = "points,trial,iteration,compile_ns,materialize_input_ns,apply_ns"
        lines = [f"{points},{trial},{iteration},1,2,3" for points in (1, 100, 1000)
                 for trial in range(1, 6) for iteration in range(1, 65)]
        with TemporaryDirectory() as temp:
            file = Path(temp) / "measurements"
            def read_rows(rows):
                file.write_text("\n".join([header, *rows]) + "\n")
                return evaluate("gateway", kind="mapping_profile", path=str(file))

            actual = read_rows(lines)
            self.assertEqual(actual["iterations"], 960)
            self.assertEqual(len(actual["trials"]), 45)
            self.assertTrue(all(row["observations"] == 64 and row["p99_ns"] in (1, 2, 3)
                                for row in actual["trials"]))
            for final in ("", lines[0], "1000,5,64,0,2,3", "1000,5,64,1,2,3,4", "1000,5,65,1,2,3"):
                with self.subTest(final=final), self.assertRaises(ValueError):
                    read_rows([*lines[:-1], final] if final else lines[:-1])

    def state_samples(self):
        rows = []
        for (workload, devices, points, dirty, payload), metrics in STATE_COORDINATES.items():
            for trial in range(1, 6):
                row = dict.fromkeys(metrics.split(), 1)
                row.update(workload=workload, devices=devices, points_per_device=points, dirty_points=dirty,
                           payload_bytes=payload, run=trial, p50_ns=trial, p95_ns=trial+1, p99_ns=trial+2,
                           max_ns=trial+3, post_drop_leak_bytes=0)
                if "torn_reads" in row:
                    row["torn_reads"] = 0
                rows.append(row)
        return {"domain": "collection", "rows": rows, "processes": {"state": [
            {"run": trial, "real_s": 4, "user_cpu_s": 1, "sys_cpu_s": 2, "peak_rss_bytes": 100}
            for trial in range(1, 6)]}}

    def test_rust_aggregation_preserves_every_registered_state_window(self):
        trials = self.state_samples()
        rows = trials["rows"]
        measured = evaluate("component_trials", **trials)
        summary, failures = measured["summary"], measured["failures"]
        self.assertFalse(failures)
        self.assertEqual(len(summary), 14)
        self.assertTrue(all(row["median_p99_ns"] == 5 and row["runs"] == 5 for row in summary))
        rows[-1]["post_drop_leak_bytes"] = 1
        failures = evaluate("component_trials", **trials)["failures"]
        self.assertTrue(any("retained memory" in error for error in failures))

    def test_original_shutdown_remeasurement_replays_both_cohorts(self):
        registry = json.loads(REGISTRY.read_bytes())
        index = {"schema_version": 3, "scales": [10_000], "pairs": 5, "peer": {}, "validator": {},
                 "products": {"baseline": {}, "candidate": {}},
                 "source_sha256": {"baseline": "frozen", "candidate": "current"}}
        rejected = {"points": 10_000, "workbook_sha256": ["identical-workbook"], "observed_pairs": 0, "pair_medians": {},
                    "pairs": [{"pair": 1, "order": ["baseline", "candidate"], "measured": {
            "baseline": {"state": "FAILED"}, "candidate": {"state": "OBSERVED", "ingress_sha256": "first"}}}]}
        fresh = {"points": 10_000, "workbook_sha256": ["identical-workbook"], "pairs": [
            {"pair": trial, "order": ["baseline", "candidate"], "measured": {
                role: {"state": "OBSERVED", "ingress_sha256": f"{trial}-{role}"} for role in ("baseline", "candidate")}}
            for trial in range(1, 6)]}
        with TemporaryDirectory() as temp:
            root = Path(temp)
            def measure(path, _points, _count, _policy, _roles, _peer, _validator, **kwargs):
                if path.name == "points-10000-remeasurement":
                    path.mkdir(exist_ok=True)
                    self.assertIsNone(kwargs.get("rejected_at"))
                    return dict(fresh)
                if kwargs["replay"]:
                    self.assertEqual(kwargs["rejected_at"], 1)
                return dict(rejected)
            with (patch("performance.observe_zero_rules.measure_scale", side_effect=measure) as runs,
                  patch("performance.observe_zero_rules.authenticated_retry_pair", return_value=1),
                  patch("performance.observe_zero_rules.prove_remeasurement_order") as order):
                actual, = compare_scales(root, registry, index, replay=False, suite="collection")
                replayed, = compare_scales(root, registry, index, replay=True, suite="collection")
            self.assertEqual(actual, replayed)
            self.assertEqual(index[REFERENCE_SHUTDOWN_KEY], 1)
            self.assertEqual(actual["pairs"], fresh["pairs"])
            self.assertEqual(actual["rejected_reference_shutdown"]["failed_pair"], 1)
            self.assertEqual(runs.call_count, 5)
            self.assertEqual(order.call_count, 2)
            for changed in ({"scales": [1000]}, {REFERENCE_SHUTDOWN_KEY: True}, {"schema_version": 2}):
                with self.assertRaisesRegex(ValueError, "substituted or exceeded"):
                    compare_scales(root, registry, {**index, **changed}, replay=True, suite="collection")

    def test_frozen_shutdown_requires_original_role_and_exact_terminal(self):
        root = REGISTRY.parents[3]
        with TemporaryDirectory(dir=root / "target") as temp:
            directory = Path(temp)
            output = directory / "baseline"
            output.mkdir()
            coordinates = {"points": 10_000, "channels": [{"sha256": "original-workbook"}]}
            plan = directory / "baseline.json"
            plan.write_text(json.dumps({"role": "baseline", **coordinates}))
            (directory / "baseline.stdout").touch()
            stderr = directory / "baseline.stderr"
            stderr.write_text(REFERENCE_SHUTDOWN_ERROR + "\n")
            path = directory / "baseline-terminal.json"
            terminal = {"state": "FAILED", "exit_code": 1,
                        "argv": ["node", str(BENCHMARK), str(plan), str(output)],
                        "cwd": str(root), "target": str(root / "target"),
                        "environment_stop": None, "external_signal": None, "runner_error": None,
                        "unretired_group_members_after_leader_exit": [],
                        "log": artifact(directory / "baseline.stdout"), "stderr": artifact(stderr)}
            path.write_text(json.dumps(terminal))
            (output / "process-retirement.json").write_text(json.dumps({
                "gateway": {"code": None, "signal": "SIGKILL"},
                "peers": [{"peer": "channel-1-peer", "code": None, "signal": "SIGTERM", "drain": None}],
            }))
            (output / "channel-1-applied.json").write_text(json.dumps({
                "id": 1, "actual_devices": list(range(10)), "workbook_sha256": "original-workbook",
                "current": {"state": "active", "appliedRevision": "1", "desiredRevision": "1"},
            }))
            (output / "channel-1-peer.jsonl").write_text(
                '{"mode":"tcp","library":"3.2.0"}\n{"function":3,"reads":1,"writes":0}\n')
            for side, successful in (("start", 4), ("end", 5)):
                (output / f"{side}.prom").write_text("".join(
                    f'ng_gateway_southward_collect_cycle_seconds_count{{channel_id="1",result="{field}"}} {count}\n'
                    for field, count in (("success", successful), ("failed", 0), ("timeout", 0))))
            self.assertEqual(original_shutdown_failure(directory, coordinates, BENCHMARK)["collectors"]["success"], 1)
            path.write_text(json.dumps({**terminal, "external_signal": 9}))
            with self.assertRaisesRegex(ValueError, "did not run the pinned"):
                original_shutdown_failure(directory, coordinates, BENCHMARK)
            path.write_text(json.dumps(terminal))
            (output / "end.prom").write_bytes((output / "start.prom").read_bytes())
            with self.assertRaisesRegex(ValueError, "collectors failed"):
                original_shutdown_failure(directory, coordinates, BENCHMARK)

    def test_dirty_collector_failure_replaces_both_roles_and_keeps_original_evidence(self):
        registry = json.loads(REGISTRY.read_bytes())
        shape = {"scope": "fixed_dirty", "points": 1000, "changed": 100}
        rejected = {"state": "FAILED", "exit_code": 0, "collectors": {
            "success": 8, "failed": 1, "timeout": 0, "scrapes_sha256": {"start": "1" * 64, "end": "2" * 64}},
            "real_modbus_reads": [{"reads": 8, "trace_sha256": "4" * 64}],
            "raw_sha256": {key: f"{idx:064x}" for idx, key in enumerate((
                "relay-terminal.json", "relay-ready.json", "baseline-terminal.json", "baseline.json", "ingress.tsv"))}}
        index = {"suite": "foundation", "pairs": 5, "shapes": [shape]}
        results = {}
        def successful(path):
            return {"state": "PASSED", "ingress_sha256": f"ingress-{path.name}",
                    "dirty_sha256": f"dirty-{path.name}", "broker_sha256": f"broker-{path.name}",
                    "resources": {edge: {"thermal_state": "nominal"} for edge in ("start", "end")},
                    "commit_points_per_second": 100, "broker_points_per_second": 100}
        def producer(path, _index, role, _shape, _recipe):
            path.mkdir()
            start = 2 * len(results)
            (path / f"{role}-terminal.json").write_text(json.dumps(
                {"monotonic_ns": {"start": start, "end": start+1}, "elapsed_seconds": 1 / 1_000_000_000}))
            results[path.name] = successful(path)
            if path.name == "fixed_dirty-1000-100-1-baseline":
                raise ValueError("original collector reported a timeout")
            return results[path.name]
        with (TemporaryDirectory(dir=REGISTRY.parents[3] / "target") as temp,
              patch("performance.observe_dirty.approved_baseline_limits", return_value={}),
              patch("performance.observe_dirty.observe_round", side_effect=producer),
              patch("performance.observe_dirty.original_collector_failure", return_value=rejected),
              patch("performance.observe_dirty.paired_scope",
                    side_effect=lambda shape, pairs, *_args, **_kw: {**shape, "pairs": pairs}),
              patch("performance.observe_dirty.read_round", side_effect=lambda path, *_args: results[path.name])):
            work = Path(temp)
            measured, = make_observations(work, index, registry, replay=False)
            replayed, = make_observations(work, index, registry, replay=True)
            with self.assertRaisesRegex(ValueError, "Invalid baseline input-loss replacement roster"):
                make_observations(work, {**index, "suite": "lifecycle"}, registry, replay=True)
        self.assertEqual(measured, replayed)
        self.assertEqual(index[BASELINE_COLLECTOR_RESAMPLES], {"1": 1})
        self.assertEqual(len(measured["pairs"]), 5)
        self.assertEqual(measured["discarded_original_collector_failure"][0]["baseline"], rejected)
        self.assertEqual(list(results)[:4], ["fixed_dirty-1000-100-1-baseline", "fixed_dirty-1000-100-1-candidate",
                                              "fixed_dirty-1000-100-1-attempt-2-baseline", "fixed_dirty-1000-100-1-attempt-2-candidate"])

    def test_fixed_change_repair_binds_only_the_two_approved_collection_coordinates(self):
        registry = json.loads(REGISTRY.read_bytes())
        selected = shapes(registry)
        method = baseline_method(registry, selected, "collection")
        self.assertEqual({key for key, variant in method["selection"].items() if variant == "baseline-repaired"},
                         {"fixed_dirty-100000-1", "fixed_dirty-100000-100"})
        index = {
            "suite": "collection", "schema_version": 3, "baseline_method": method,
            "products": {role: dict.fromkeys(("host", "image", "thingsboard"), role)
                         for role in ("baseline", "baseline-repaired", "candidate")},
            "source_sha256": {role: role + "-source" for role in ("baseline", "baseline-repaired", "candidate")},
            "inputs": {"peer": "peer", "validator": "validator", "workbooks": {str(s["points"]): [] for s in selected}},
        }
        self.assertEqual(verify_baseline_method(index, registry, selected, "collection"), method)
        for shape in selected:
            for role in ("baseline", "candidate"):
                plan = plan_for(Path("paired"), index, role, shape, {}, {"ports": [1883]})
                chosen = role if role == "candidate" else method["selection"][coordinate(shape)]
                self.assertEqual((plan["host"], plan["source_sha256"]), (chosen, chosen + "-source"))
        bad_assignment = deepcopy(index)
        bad_assignment["baseline_method"]["selection"]["fixed_dirty-1000-1"] = "baseline-repaired"
        bad_patch = deepcopy(index)
        bad_patch["baseline_method"]["patch_sha256"] = "0" * 64
        bad_type = deepcopy(index)
        bad_type["baseline_method"]["coordinates"][0]["changed"] = True
        for wrong in (bad_assignment, bad_patch, bad_type, {**index, "schema_version": 2},
                      {key: val for key, val in index.items() if key != "baseline_method"}):
            with self.assertRaisesRegex(ValueError, "substituted a baseline"):
                verify_baseline_method(wrong, registry, selected, "collection")
        for suite in ("foundation", "lifecycle"):
            self.assertIsNone(baseline_method(registry, selected, suite))
            with self.assertRaisesRegex(ValueError, "substituted a baseline"):
                verify_baseline_method({**index, "suite": suite, "schema_version": 2}, registry, selected, suite)

    def test_fixed_change_reference_changes_exactly_the_registered_cancellation_files(self):
        registry = json.loads(REGISTRY.read_bytes())
        reference, git_files, _, original = baseline_sources(registry, "fixed_dirty")
        repaired_ref, repaired_files, _, repaired = baseline_sources(registry, "fixed_dirty", cancellation_repair=True)
        self.assertEqual((reference, git_files), (repaired_ref, repaired_files))
        first, second = {**git_files, **original}, {**git_files, **repaired}
        self.assertEqual({name for name in first.keys() | second.keys() if first.get(name) != second.get(name)},
                         CANCELLATION_REPAIR_FILES)
        with self.assertRaisesRegex(ValueError, "not registered"):
            baseline_sources(registry, "sparse_dirty", cancellation_repair=True)

    def test_independent_fragments_cover_every_original_register_exactly_once(self):
        def record(value):
            sample = {"pointId": value + 1, "pointKey": f"p1-0-{value}", "value": value,
                      "receivedTime": "2026-12-09T00:00:00Z", "origin": {}, "freshness": "current",
                      "updateKind": "observation"}
            return json.dumps({"mapped": {"batchTime": 42, "points": 1, "revision": "a", "registers": [value]},
                               "samples": {"values": [sample], "kind": "telemetry"}, "sampleContract": "boot"}) + "\n"
        with TemporaryDirectory() as temporary:
            path = Path(temporary) / "broker.jsonl"
            path.write_text(record(1) + record(0))
            observed, late, batches = evaluate("mapping", kind="broker", points=2, broker={"a": str(path)})["a"]
            self.assertEqual((observed, late, batches), (2, 0, 1))
            for invalid in (record(1), record(1) + record(1)):
                path.write_text(invalid)
                with self.assertRaises(ValueError):
                    evaluate("mapping", kind="broker", points=2, broker={"a": str(path)})

    def test_mapped_delivery_has_a_real_prior_compilation(self):
        compile_row = "compile\t9\t1\t0\t5\t1\t2\t256\n"
        encoded = "encode\t9\t0\t7\t1\t1\t8\t3\t42\t91\t4\n"
        with TemporaryDirectory() as temporary:
            file = Path(temporary) / "mapping.tsv"
            file.write_text(compile_row + encoded)
            parsed = evaluate("mapping", kind="codec", timing=str(file), points=2, pid=9, app=7)
            self.assertEqual((parsed["records"]["0"]["first_point"], parsed["plans"]["1"]["allocations"]), (4, 2))
            for invalid in (encoded, compile_row + compile_row + encoded, compile_row.replace("\t2\t256", "\t0\t0") + encoded):
                file.write_text(invalid)
                with self.assertRaises(ValueError):
                    evaluate("mapping", kind="codec", timing=str(file), points=2, pid=9, app=7)

    def test_compact_outcome_keeps_measured_costs_without_raw_batches(self):
        result = measured_round({"state": "OBSERVED", "ingress": {
            "p99_ns": 87, "allocated_bytes": 384, "committed_batch_ids": [1, 2, 3]},
            "resources": {"end": {"rss_bytes": 8192}}, "clients": [{"accepted": 8, "latency_ns": {"p95_ns": 322}}]})
        self.assertEqual(result["ingress"], {"p99_ns": 87, "allocated_bytes": 384})
        self.assertEqual(result["resources"]["end"]["rss_bytes"], 8192)
        self.assertEqual(result["clients"][0]["latency_ns"]["p95_ns"], 322)

    def test_scoped_compiler_cache_is_verified_at_the_same_owner(self):
        with TemporaryDirectory() as temporary:
            directory = Path(temporary)
            def collect(scope):
                work = scope / "zero-rules"
                selected = baseline_build_environment(work, {})
                self.assertEqual(selected["CARGO_BUILD_BUILD_DIR"], str(directory / "baseline-build-cache"))
                verify_baseline_storage(work, {"cargo_build_dir": selected["CARGO_BUILD_BUILD_DIR"]})
                for stale in ({}, {"cargo_build_dir": str(scope / "baseline-build-cache")}):
                    with self.assertRaisesRegex(ValueError, "different baseline intermediate"):
                        verify_baseline_storage(work, stale)
                return None, []
            measure_host(directory, "zero", collect)

    def test_persistent_preparation_requires_each_real_generation_and_no_steady_rebuild(self):
        def batch(phase, sequence, config, session):
            start = sequence * 100
            rows = [
                ("host_coverage", phase, sequence, "-", "-", "-", start, start + 1, "ok", 1, 64, "-", "-", "-", "-"),
                ("native_prepare", phase, sequence, config, session, sequence, start + 2, start + 3,
                 "ok", 1, 64, "-", "-", 1, sequence),
                ("first_use", phase, sequence, config, session, sequence, start + 4, start + 4,
                 "ok", "-", "-", "-", "-", "-", "-"),
            ]
            return "".join("\t".join(map(str, row)) + "\n" for row in rows).encode()

        initial = batch("initial", 1, 1, 1)
        steady = batch("steady", 2, 1, 1)
        reconnect = batch("reconnect", 3, 1, 2)
        changed = batch("reconfigured", 4, 2, 1)
        with TemporaryDirectory() as tmp:
            path = Path(tmp) / "trace.tsv"
            path.write_bytes(NATIVE_SCHEMA + NATIVE_COLUMNS + initial + reconnect + changed)
            result = evaluate("preparation", path=str(path), role="candidate", persistent=True, full=False)
            self.assertEqual(result["phases"]["steady"]["host_coverage"]["count"], 0)
            self.assertIsNone(result["phases"]["steady"]["host_coverage"]["p99_ns"])
            for invalid in (initial + steady + reconnect + changed, initial + changed):
                path.write_bytes(NATIVE_SCHEMA + NATIVE_COLUMNS + invalid)
                with self.assertRaisesRegex(ValueError, "Persistent Modbus"):
                    evaluate("preparation", path=str(path), role="candidate", persistent=True, full=False)

    def test_preparation_cannot_substitute_the_other_roles_schema(self):
        with TemporaryDirectory() as tmp:
            trace = Path(tmp) / "events.tsv"
            for role, wrong in (("baseline", NATIVE_SCHEMA + NATIVE_COLUMNS),
                                ("candidate", FROZEN_SCHEMA + FROZEN_COLUMNS),
                                ("candidate", NATIVE_SCHEMA + FROZEN_COLUMNS)):
                trace.write_bytes(wrong)
                with self.subTest(role=role, header=wrong), self.assertRaisesRegex(ValueError, "trace schema"):
                    evaluate("preparation", path=str(trace), role=role, persistent=False, full=False)

    def test_all_unknown_coordinates_with_correct_cardinality_are_refused(self):
        rows = [{"_suite": suite["id"], "workload": f"unregistered_{i}", "run": trial}
                for suite in PROFILERS for i in range(suite["expected_records"]) for trial in range(1, 6)]
        self.assertEqual(len(rows), 115)
        with self.assertRaisesRegex(ValueError, "Unregistered"):
            evaluate("component_trials", domain="delivery", rows=rows, processes={})

    def test_one_coordinate_cannot_satisfy_another_trial_or_scale(self):
        trials = self.state_samples()
        rows = trials["rows"]
        evaluate("component_trials", **trials)
        for broken in (rows[:-1], rows[:-1] + [rows[-2]], [{**rows[0], "run": True}, *rows[1:]],
                       [{**rows[0], "retained_bytes_peak": None}, *rows[1:]],
                       [{**rows[0], "retained_bytes_peak": 1.25}, *rows[1:]],
                       [{**rows[0], "dirty_points": True}, *rows[1:]]):
            with self.assertRaises(ValueError):
                evaluate("component_trials", **{**trials, "rows": broken})

    def test_worker_must_supply_actual_allocation_and_serialization_metrics(self):
        for key, field in [(("codec", "d2_borrowed_vs_owned_1000"), "borrowed_allocations"),
                           (("ws", "ws_sparse_delta_128"), "serializations_total")]:
            self.assertIn(field, DELIVERY_COORDINATES[key].split())
            with self.assertRaisesRegex(ValueError, "invalid measurement"):
                row = dict.fromkeys(DELIVERY_COORDINATES[key].split(), 1)
                row.update(_suite=key[0], workload=key[1], run=1, json_byte_identical=True)
                del row[field]
                evaluate("component_trials", domain="delivery", rows=[row], processes={})


def register_span(index, count, revision, epoch, predecessor=0):
    received = 1000 * epoch + revision
    return f"points\t{index + 1}\t{index}\t1\t{index}\t{count}\t1\t{revision}\t{received}\t{1000 * epoch}\t{epoch}\t1\t{predecessor}\t0"


def mapped_register(index, revision, epoch):
    timestamp = f"1970-01-01T00:00:00.{1000 * epoch + revision:09}Z"
    return {"pointId": index + 1, "pointKey": f"p1-0-{index}", "value": index, "valueType": 4,
            "origin": {"configEpoch": str(epoch), "sessionEpoch": "1", "sourceEpoch": None, "sourceId": None},
            "receivedTime": timestamp, "stateChangedAt": f"1970-01-01T00:00:00.{1000 * epoch:09}Z",
            "freshness": "current", "updateKind": "observation", "sourceTime": None, "sourceTimeStatus": "notProvided",
            "sourceQuality": {"validity": "unknown", "test": None, "raw": None}, "protocolTime": None,
            "timeQuality": None, "dataTime": {"time": timestamp, "origin": "gatewayReceived",
                                             "fallback": {"kind": "unavailable", "status": "notProvided"}}}


class SelectionFixture:
    """Build a bounded independent stream and keep only accepted prefixes for negative tests."""
    def __init__(self, path):
        self.path = path
        self.fragments = []
        self.observer = evaluate("mapping", kind="selections", points=3, lineage=str(path), fragments=[])

    def append(self, route, timestamp, samples):
        item = {"route": route, "time": timestamp, "values": samples}
        evaluate("mapping", kind="selections", points=3, lineage=str(self.path), fragments=[*self.fragments, item])
        self.fragments.append(item)

    def coverage(self):
        return evaluate("mapping", kind="selections", points=3, lineage=str(self.path), fragments=self.fragments,
                        finish=True)


def write_mapped_owner_trace(path, *, final_count=3):
    lines = ["mapped-delivery-v1",
             "publish\t1\t1\t11", register_span(0, 3, 1, 1), "admit\t1\t1", register_span(0, 2, 1, 1),
             "select\t1\t1\t11", register_span(0, 1, 1, 1),
             "publish\t1\t2\t12", register_span(0, 3, 2, 1, 1), "admit\t1\t1", register_span(0, 2, 2, 1, 1), register_span(2, 1, 2, 1),
             "select\t1\t1\t12", register_span(0, final_count, 2, 1),
             "publish\t2\t1\t21", register_span(0, 3, 1, 2), "admit\t2\t2", register_span(0, 3, 1, 2),
             "select\t2\t2\t21", register_span(0, 3, 1, 2)]
    write_owner_rows(path, lines[1:])
    return SelectionFixture(path)


def write_owner_rows(path, rows):
    path.write_text(f"mapped-delivery-v1\t{len(rows)}\t65536\t96\n" + "\n".join(rows) + "\n")


class MappedDeliveryCoverage(unittest.TestCase):
    def test_immutable_selected_fragments_and_both_actual_replacements(self):
        with TemporaryDirectory() as directory:
            graph = write_mapped_owner_trace(Path(directory) / "trace")
            graph.append("a", 12, [mapped_register(i, 2, 1) for i in range(3)])
            graph.append("a", 11, [mapped_register(0, 1, 1)])
            graph.append("b", 21, [mapped_register(i, 1, 2) for i in range(3)])
            routes = graph.coverage()["routes"]
            expected = dict(published_points=6, broker_physical_points=4, broker_retained_points=0,
                            superseded_at_source=1, superseded_in_ledger=1, final_points=3,
                            complete_publications=1, physical_publications=2)
            self.assertEqual({field: routes["a"][field] for field in expected}, expected)
            self.assertEqual({v["owner"] for v in routes["a"]["replacement_examples"].values()}, {"source", "sink"})
            self.assertEqual(len(routes["a"]["final_readback_sha256"]), 64)

    def test_selected_hole_wrong_time_and_omitted_terminal_point_fail(self):
        with TemporaryDirectory() as directory:
            path = Path(directory) / "trace"
            graph = write_mapped_owner_trace(path)
            with self.assertRaisesRegex(ValueError, "exact host selection"):
                graph.append("a", 12, [mapped_register(0, 2, 1), mapped_register(2, 2, 1)])
            with self.assertRaisesRegex(ValueError, "exact host selection"):
                graph.append("a", 12, [mapped_register(i, 1, 1) for i in range(3)])
            graph.append("a", 12, [mapped_register(i, 2, 1) for i in range(3)])
            graph.append("b", 21, [mapped_register(i, 1, 2) for i in range(3)])
            with self.assertRaisesRegex(ValueError, "never reached Kafka"):
                graph.coverage()
            graph = write_mapped_owner_trace(path, final_count=2)
            graph.append("a", 11, [mapped_register(0, 1, 1)])
            graph.append("a", 12, [mapped_register(i, 2, 1) for i in range(2)])
            graph.append("b", 21, [mapped_register(i, 1, 2) for i in range(3)])
            with self.assertRaisesRegex(ValueError, "lost the final revision"):
                graph.coverage()

    def test_last_physical_value_requires_exact_terminal_freshness_readback(self):
        with TemporaryDirectory() as directory:
            path = Path(directory) / "trace"
            write_mapped_owner_trace(path)
            original = path.read_text()
            final = register_span(2, 1, 3, 1).rsplit("\t", 1)[0]
            # A lifecycle update advances semantic state and preserves source receipt and observation counters.
            def retained(predecessor):
                fields = final.split("\t")
                fields[6], fields[9], fields[12] = "2", "4000", str(predecessor)
                return "\t".join([*fields, "2"])
            capture = ["publish\t1\t3\t13", register_span(0, 3, 3, 1, 2),
                       "admit\t1\t1", register_span(0, 3, 3, 1, 2),
                       "select\t1\t1\t13", register_span(0, 2, 3, 1),
                       "admit\t1\t1", retained(3), "select\t1\t1\t14", retained(0)]
            anchor = "publish\t2\t1\t21"
            write_owner_rows(path, original.replace(anchor, "\n".join([*capture, anchor])).splitlines()[1:])
            graph = SelectionFixture(path)
            for ts, values in [(11, [mapped_register(0, 1, 1)]),
                                (12, [mapped_register(i, 2, 1) for i in range(3)]),
                                (13, [mapped_register(i, 3, 1) for i in range(2)])]:
                graph.append("a", ts, values)
            terminal = mapped_register(2, 3, 1)
            terminal.update(stateChangedAt="1970-01-01T00:00:00.000004000Z", updateKind="freshness", freshness="recovering")
            terminal["dataTime"] = {"time": terminal["stateChangedAt"], "origin": "gatewayStateChanged", "fallback": None}
            graph.append("a", 14, [terminal])
            graph.append("b", 21, [mapped_register(i, 1, 2) for i in range(3)])
            self.assertEqual(graph.coverage()["routes"]["a"]["broker_retained_points"], 1)

    def test_final_scan_must_match_the_physical_peer_source_and_complete_broker_group(self):
        with TemporaryDirectory() as directory:
            peer = Path(directory) / "peer.jsonl"
            reads = [{"function": 3, "address": offset, "quantityOrValue": 2 if offset == 0 else 1, "reads": i}
                     for i, offset in enumerate([0, 2, 0, 2, 0, 2], 1)]
            peer.write_text("".join(json.dumps(row) + "\n" for row in reads))
            cuts = {route: {"first_read": first, "last_read": first+1, "first_request_ms": start,
                            "next_scan_ms": start+10, "confirmed_timestamp_ms": start+2, "acknowledged_operations": "3"}
                    for route, first, start in (("a", 1, 10), ("b", 5, 20))}
            rows = {route: [{"physical_observation": True, "points": size, "timestamp_ms": cut["confirmed_timestamp_ms"]}
                            for size in (1, 2)] for route, cut in cuts.items()}
            coverage = {route: {"final_source_timestamp_ms": cut["confirmed_timestamp_ms"]} for route, cut in cuts.items()}
            samples = {"observed_revisions": rows, "delivery_coverage": {"routes": coverage}}
            self.assertEqual(verify_last_scans(peer, cuts, 3, 6, samples), cuts)
            with self.assertRaisesRegex(ValueError, "another physical read"):
                verify_last_scans(peer, cuts, 3, 7, samples)
            coverage["b"]["final_source_timestamp_ms"] += 1
            with self.assertRaisesRegex(ValueError, "earlier publication"):
                verify_last_scans(peer, cuts, 3, 6, samples)
            coverage["b"]["final_source_timestamp_ms"] -= 1
            reads[-1]["address"] = 1
            peer.write_text("".join(json.dumps(row) + "\n" for row in reads))
            with self.assertRaisesRegex(ValueError, "final scan has a hole"):
                verify_last_scans(peer, cuts, 3, 6, samples)

    def test_distinct_freshness_transitions_require_owner_evidence_and_increasing_state_time(self):
        def retirement(state, changed, semantic, predecessor):
            tokens = register_span(0, 1, 1, 1, predecessor).split("\t")
            tokens[6], tokens[9], tokens[13] = str(semantic), str(changed), str(state)
            return "\t".join(tokens)

        def record(route, stamp, sample):
            return json.dumps({"sampleContract": "boot", "samples": {"kind": "telemetry", "values": [sample]},
                               "mapped": {"batchTime": stamp, "revision": route, "points": 1, "registers": [sample["value"]]}})

        with TemporaryDirectory() as directory:
            path = Path(directory) / "owner"
            a, b = (Path(directory) / r for r in ("a", "b"))
            for second, changed, passed in [(2, 11000, True), (1, 11000, False), (2, 9000, False)]:
                with self.subTest(state=second, changed=changed):
                    rows = ["publish\t1\t1\t11", register_span(0, 1, 1, 1), "admit\t1\t1", register_span(0, 1, 1, 1),
                            "select\t1\t1\t11", register_span(0, 1, 1, 1)]
                    messages = [record("a", 11, mapped_register(0, 1, 1))]
                    for code, ns, semantic, ts in [(1, 10000, 2, 12), (second, changed, 3, 13)]:
                        rows += ["admit\t1\t1", retirement(code, ns, semantic, 1),
                                 f"select\t1\t1\t{ts}", retirement(code, ns, semantic, 0)]
                        sample = mapped_register(0, 1, 1)
                        sample.update(freshness={1: "stale", 2: "recovering"}[code], updateKind="freshness",
                                      stateChangedAt=f"1970-01-01T00:00:00.{ns:09}Z")
                        sample["dataTime"] = {"time": sample["stateChangedAt"], "origin": "gatewayStateChanged", "fallback": None}
                        messages.append(record("a", ts, sample))
                    rows += ["publish\t2\t1\t21", register_span(0, 1, 1, 2), "admit\t2\t2", register_span(0, 1, 1, 2),
                             "select\t2\t2\t21", register_span(0, 1, 1, 2)]
                    write_owner_rows(path, rows)
                    a.write_text("\n".join(messages) + "\n")
                    b.write_text(record("b", 21, mapped_register(0, 1, 2)) + "\n")
                    inputs = dict(kind="broker", points=1, lineage=str(path), broker={"a": str(a), "b": str(b)})
                    if passed:
                        self.assertEqual(evaluate("mapping", **inputs)["broker_fragments"], 4)
                    else:
                        with self.assertRaisesRegex(ValueError, "regressing mapped freshness"):
                            evaluate("mapping", **inputs)

    def test_complete_row_count_and_broker_evidence_are_required(self):
        with TemporaryDirectory() as directory:
            path = Path(directory) / "trace"
            graph = write_mapped_owner_trace(path)
            original = path.read_bytes()
            self.assertEqual(graph.observer["arena_layout_bytes"], 65536 * 96)
            path.write_text("\n".join(path.read_text().splitlines()[:-2]) + "\n")
            with self.assertRaisesRegex(ValueError, "Truncated"):
                SelectionFixture(path)
            path.write_bytes(original)
            wrong = mapped_register(0, 1, 1)
            wrong["sourceQuality"]["validity"] = "good"
            with self.assertRaisesRegex(ValueError, "physical quality"):
                graph.append("a", 11, [wrong])

    def test_source_and_destination_may_not_substitute_or_invent_a_revision(self):
        with TemporaryDirectory() as directory:
            path = Path(directory) / "trace"
            write_mapped_owner_trace(path)
            valid = path.read_text()
            for old, new, reason in (
                    (register_span(0, 3, 1, 1), register_span(0, 2, 1, 1), "commit the registered device"),
                    ("admit\t1\t1\n" + register_span(0, 2, 1, 1), "admit\t1\t1", "bypassed"),
                    ("publish\t1\t2\t12\n" + register_span(0, 3, 2, 1, 1), "publish\t1\t2\t12\n" + register_span(0, 3, 3, 1), "authoritative point revision"),
                    ("admit\t1\t1\n" + register_span(0, 2, 2, 1, 1), "admit\t1\t1\n" + register_span(0, 2, 2, 1), "actual destination predecessor"),
                    ("select\t1\t1\t11\n" + register_span(0, 1, 1, 1), "select\t1\t1\t11\n" + register_span(0, 1, 1, 2), "never published")):
                with self.subTest(reason=reason):
                    write_owner_rows(path, valid.replace(old, new, 1).splitlines()[1:])
                    with self.assertRaisesRegex(ValueError, reason):
                        SelectionFixture(path)


if __name__ == "__main__":
    unittest.main()
