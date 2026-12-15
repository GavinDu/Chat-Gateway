import importlib.util
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("collect_e2e_evidence.py")
SPEC = importlib.util.spec_from_file_location("collect_e2e_evidence", SCRIPT)
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


class EvidenceSummaryTests(unittest.TestCase):
    def test_nearest_rank_uses_ceiling_rank(self):
        self.assertEqual(MODULE.nearest_rank([10, 20, 30, 40], 95), 40)
        self.assertEqual(MODULE.nearest_rank([10, 20, 30, 40], 50), 20)
        self.assertIsNone(MODULE.nearest_rank([], 95))

    def test_summary_separates_provider_attempts_from_requests(self):
        requests = [
            {"provider": "chatgpt", "answered": True, "duration_ms": 1200},
            {"provider": "metaai", "answered": False, "duration_ms": 500},
        ]
        details = [{
            "spans": [
                {"provider": "chatgpt", "name": "attempt_dispatched"},
                {"provider": "metaai", "name": "attempt_dispatched"},
                {"provider": "metaai", "name": "attempt_failed"},
            ]
        }]
        summary = MODULE.summarize_audit(requests, details)
        self.assertEqual(summary["provider_summary"]["chatgpt"]["requests"], 1)
        self.assertEqual(summary["provider_summary"]["chatgpt"]["attempts"], 1)
        self.assertEqual(summary["provider_summary"]["metaai"]["attempt_failures"], 1)
        self.assertEqual(summary["provider_summary"]["metaai"]["answered_rate"], 0.0)

    def test_safe_id_rejects_path_traversal(self):
        for value in ("../private", "a/b", "", "short"):
            with self.subTest(value=value):
                with self.assertRaises(MODULE.CaptureError):
                    MODULE.safe_id(value)


if __name__ == "__main__":
    unittest.main()
