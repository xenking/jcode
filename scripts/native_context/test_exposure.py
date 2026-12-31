import unittest

from exposure import by_tool, distribution, labels, scenario


class CostTest(unittest.TestCase):
    def setUp(self):
        self.sizes = {"A": {"root": 0}, "C": {"root": 7, "worker": 7}, "D": {"root": 11, "worker": 7}}
        self.row = dict(requests=5, history_bytes=1000, history_tokens=245, warm_delta_bytes=120,
                        forced_calls=0, forced_request_tokens=0, forced_request_bytes=0)

    def test_navigation_and_ineligible_sessions(self):
        result = scenario("D", "main", "provider_native", self.row, self.sizes)
        self.assertEqual(result["cold_estimated_bytes"], 1035)
        self.assertEqual(result["warm_delta_estimated_bytes"], 127)
        self.assertEqual(scenario("D", "worker", "worker_or_child", self.row, self.sizes), result)
        for gate in ("migration", "profile", "unknown_or_owned_route"):
            self.assertEqual(scenario("C", "main", gate, self.row, self.sizes)["schema_all_bytes"], 0)

    def test_charges_extra_forced_request_once(self):
        self.row.update(forced_calls=1, forced_request_tokens=25, forced_request_bytes=100)
        data = scenario("D", "main", "plaintext_probe", self.row, self.sizes)
        self.assertEqual(data["cold_estimated_bytes"], 1166)
        self.assertEqual(data["warm_delta_estimated_bytes"], 131)
        self.assertEqual(data["warm_plus_cold_fold_bytes"], 242)
        self.assertEqual(data["estimated_requests"], 6)
        self.assertEqual(data["estimated_history_with_fold_calls"], 270)
        with self.assertRaises(ValueError):
            scenario("D", "main", "provider_native", self.row, self.sizes)

    def test_samples_and_private_labels(self):
        self.assertEqual(distribution([4, 1, 2, 3])["p50"], 2.5)
        self.assertEqual(distribution(list(range(20)))["p95"], 18)
        with self.assertRaises(ValueError):
            labels(dict(runtime_provider="private-route", route="plain_text", fold_gate="profile"))
        with self.assertRaises(ValueError):
            by_tool({}, {"outputs_by_name": {"custom-tool": 7}})
