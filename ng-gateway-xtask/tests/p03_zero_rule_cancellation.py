"""Test the scope and receipt binding of the P03-only zero-rule baseline."""
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "verification"))

from performance import observe_zero_rules as zero


class ZeroRuleCancellationTests(unittest.TestCase):
    def setUp(self):
        self.registry = json.loads(zero.REGISTRY.read_bytes())
        self.method = zero.p03_cancellation_policy(self.registry, "P03")

    def test_role_expansion_is_zero_rule_p03_at_one_scale(self):
        coordinates = [1000, 10_000, 100_000]
        self.assertEqual(
            [zero.baseline_role(self.registry, points, phase="P01") for points in coordinates],
            ["baseline", "baseline", "baseline-repaired"],
        )
        self.assertEqual(
            [zero.baseline_role(self.registry, points, phase="P03") for points in coordinates],
            ["baseline", "baseline-repaired", "baseline-repaired"],
        )

    def test_version_and_receipt_are_bound_to_callers_phase(self):
        current = {"schema_version": 5, "baseline_method": self.method}
        zero.check_zero_method(current, self.registry, "P03")
        zero.check_zero_method({"schema_version": 2}, self.registry, "P01", archived=True)
        zero.check_zero_method({"schema_version": 3}, self.registry, "P01")
        for index, phase, archived in (
            (current, "P01", False), (current, "P03", True),
            ({"schema_version": 3}, "P03", False), ({"schema_version": 5}, "P03", False),
            ({"schema_version": 4, "baseline_method": self.method}, "P03", False),
            ({"schema_version": 5, "baseline_method": {**self.method, "patch_sha256": "0" * 64}}, "P03", False),
            ({"schema_version": 5, "baseline_method": {**self.method, "points": 1000}}, "P03", False),
        ):
            with self.subTest(index=index, phase=phase, archived=archived), self.assertRaises(ValueError):
                zero.check_zero_method(index, self.registry, phase, archived=archived)

    def test_policy_cannot_claim_a_different_coordinate(self):
        recipe = json.loads(zero.P03_CANCELLATION_POLICY.read_bytes())
        for corruption in ({"points": 1000}, {"id": "different"}, {"original_cohorts": {}}, {"reference_statistic": "maximum"}):
            with self.subTest(corruption=corruption), patch.object(zero, "read_receipt", return_value={**recipe, **corruption}):
                with self.assertRaises(ValueError):
                    zero.p03_cancellation_policy(self.registry, "P03")

    def test_historical_centers_are_not_pooled_or_replaced_by_peak(self):
        scale = {"pairs": [], "comparison": {}}
        zero.p03_original_rate_guard(scale, self.registry, self.method)
        self.assertEqual(scale["original_rate_guard"], {
            "original_cohort_medians_points_per_second": {
                "p01-cancellation-evaluation": 74_650.0, "p03-registered-preflight": 79_850.0,
            },
            "reference_points_per_second": 79_850.0,
            "minimum_candidate_points_per_second": 75_857.5,
            "meets_minimum": None,
        })

    def test_policy_rejects_missing_historical_window_and_duplicate_digest(self):
        recipe = json.loads(zero.P03_CANCELLATION_POLICY.read_bytes())
        cohorts = recipe["original_cohorts"]
        row = cohorts["p01-cancellation-evaluation"]
        for field, bad in (("original_points_per_second", [74_650] * 4),
                           ("receipt_sha256", [row["receipt_sha256"][0]] * 5)):
            wrong = {**cohorts, "p01-cancellation-evaluation": {**row, field: bad}}
            with self.subTest(field=field), patch.object(zero, "read_receipt",
                                                        return_value={**recipe, "original_cohorts": wrong}):
                with self.assertRaises(ValueError):
                    zero.p03_cancellation_policy(self.registry, "P03")

    def test_method_file_is_bound_only_in_p03_zero_rule_inputs(self):
        p01 = zero.observer_inputs(self.registry, phase="P01")
        p03 = zero.observer_inputs(self.registry, phase="P03")
        self.assertNotIn(zero.P03_CANCELLATION_POLICY, p01)
        self.assertEqual(p03 - p01, {zero.P03_CANCELLATION_POLICY})
        self.assertEqual(p01 - p03, set())

    def test_measure_and_replay_select_identical_verified_roles(self):
        index = {
            "schema_version": 5,
            "scales": [1000, 10_000, 100_000],
            "pairs": 5,
            "source_sha256": {"baseline": "original-source", "baseline-repaired": "patched-source",
                              "candidate": "candidate-source"},
            "products": {role: {"host": role + "-host", "image": role + "-image"}
                         for role in ("baseline", "baseline-repaired", "candidate")},
            "peer": "peer",
            "validator": "validator",
        }
        seen = []

        def observe(work, points, count, policy, roles, peer, validator, *, replay, benchmark):
            seen.append((points, roles["baseline"]["host"], roles["baseline"]["source_sha256"], replay))
            return {"pairs": [], "comparison": {}}

        with patch.object(zero, "measure_scale", side_effect=observe):
            recorded = zero.compare_scales(Path("work"), self.registry, index, phase="P03", replay=False)
            replayed = zero.compare_scales(Path("work"), self.registry, index, phase="P03", replay=True)
        self.assertEqual(recorded, replayed)
        self.assertEqual([r[:3] for r in seen[:3]],
                         [(1000, "baseline-host", "original-source"),
                          (10_000, "baseline-repaired-host", "patched-source"),
                          (100_000, "baseline-repaired-host", "patched-source")])
        self.assertEqual([r[:3] for r in seen[:3]], [r[:3] for r in seen[3:]])
        self.assertNotIn("original_rate_guard", recorded[0])
        self.assertIn("original_rate_guard", recorded[1])
        self.assertNotIn("original_rate_guard", recorded[2])

    def test_absolute_guard_cannot_replace_other_requirements(self):
        def check(rates, relative, thermal=True):
            scale = {
                "pairs": [{"matching_thermal_observations": thermal,
                           "measured": {"candidate": {"ingress": {"accepted": rate, "duration_ns": 10**9}}}}
                          for rate in rates],
                "comparison": {"meets_minimum_throughput": relative},
            }
            zero.p03_original_rate_guard(scale, self.registry, self.method)
            return (scale["comparison"]["meets_minimum_throughput"],
                    scale["original_rate_guard"]["meets_minimum"])

        self.assertEqual(check([74_750] * 5, True), (False, False))  # v1 result is still below the v2 guard
        self.assertEqual(check([75_857] * 5, True), (False, False))
        self.assertEqual(check([75_858] * 5, True), (True, True))
        self.assertEqual(check([75_858] * 5, False), (False, True))
        self.assertEqual(check([80_000] * 4, None), (None, None))
        self.assertEqual(check([80_000] * 5, None, thermal=False), (None, None))


if __name__ == "__main__":
    unittest.main()
