"""Validate the live phase profilers against their registered workloads before aggregation."""
from math import isfinite

from check import ROOT, require
from performance.snapshot_checkout import entry, git, identity, names


def checkout_identity():
    """Bind both dirty working trees, including untracked source, to the measurements."""
    bindings = {}
    for label, root in (("host", ROOT), ("ui", ROOT / "ng-gateway-ui")):
        contents = {str(name): entry(root, name) for name in names(root, label == "ui")}
        bindings[label] = {"head": git(root, "rev-parse", "HEAD").decode().strip(),
                           "source_sha256": identity(contents)}
    return bindings


def validate_trials(rows, coordinates, coordinate, runs):
    """Require every registered coordinate exactly once in each trial with all actual metrics."""
    seen = set()
    for row in rows:
        key = coordinate(row)
        require(key in coordinates, f"Unregistered performance coordinate: {key}")
        trial = row.get("run")
        require(type(trial) is int and 1 <= trial <= runs, f"{key}: invalid trial {trial}")
        require((key, trial) not in seen, f"{key}: repeated trial {trial}")
        seen.add((key, trial))
        for field in coordinates[key].split():
            value = row.get(field)
            if field in {"shared_arc_ptr_verified", "json_byte_identical", "snapshot_fallback_triggered"}:
                valid = type(value) is bool
            else:
                valid = type(value) in (int, float) and isfinite(value) and value >= 0
            require(valid, f"{key} trial {trial}: missing or invalid measurement {field}")
    missing = [(key, trial) for key in coordinates for trial in range(1, runs + 1)
               if (key, trial) not in seen]
    require(not missing, f"Missing performance coordinates or trials: {missing}")


STATE = "p50_ns p95_ns p99_ns max_ns ops_per_sec retained_bytes_peak post_drop_leak_bytes"
DIRTY = STATE + " iterations cow_copied_bytes_max words_scanned_per_drain"
STATE_COORDINATES = {
    **{("fixed_1_dirty_scale_devices", n, 64, 1, None): DIRTY + " retained_bytes_steady"
       for n in (100, 1000, 10000, 50000)},
    **{("fixed_1_dirty_scale_points", 1, n, 1, None): DIRTY + " retained_bytes_steady"
       for n in (64, 1024, 16384, 100000)},
    **{(name, 1, 1000, n, None): DIRTY for name, n in
       (("sparse_update", 1), ("full_page_update", 64), ("full_channel_update", 1000))},
    ("long_payload_and_old_reader", None, None, None, 32768): STATE + " iterations",
    ("config_churn_concurrent_readers", None, None, None, None):
        STATE + " reloads concurrent_reads torn_reads",
}


def state_coordinate(row):
    return tuple(row.get(field) for field in
                 ("workload", "devices", "points_per_device", "dirty_points", "payload_bytes"))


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
        "samples wire_bytes owned_p50_ns owned_p99_ns borrowed_p50_ns borrowed_p99_ns speedup json_byte_identical",
    **{("codec", f"compiled_{name}"): ENCODE for name in
       ("envelope_json_64", "kv_64", "timeseries_rows_64", "mapped_json_64", "mapped_json_256")},
    **{("ws", f"ws_{shape}_{n}"): WS + " points ticks cache_hits_total body_bytes peak_retained_bytes"
       for shape in ("sparse_delta", "full_snapshot") for n in (0, 1, 32, 128)},
    ("ws", "ws_policy_churn_128"): WS + " distinct_projections policy_rotations",
}
