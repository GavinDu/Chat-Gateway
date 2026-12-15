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


class CaptureRecordErrorTests(unittest.TestCase):
    def test_unsafe_ids_are_recorded_not_fatal(self):
        import tempfile
        from types import SimpleNamespace
        from unittest import mock

        responses = {
            "/v1/audit/requests?limit=1000&offset=0": {
                "summary": {"total": 2},
                "requests": [{"request_id": "../escape"}, {"request_id": "req-00000001"}],
            },
            "/v1/audit/requests/req-00000001": {"spans": []},
            "/v1/conversations?limit=100&offset=0": {
                "data": [{"id": "a/b"}, {"conversation_id": "conv-0000001"}],
            },
            "/v1/conversations/conv-0000001": {"messages": []},
        }

        def fake_get(_self, path, *, json_response=True):
            if path in responses:
                return responses[path]
            raise MODULE.CaptureError("http_404")

        with tempfile.TemporaryDirectory() as tmp, \
                mock.patch.object(MODULE.GatewayClient, "get", fake_get):
            args = SimpleNamespace(
                base_url="http://127.0.0.1:8080", allow_remote=False, output=tmp,
                timeout=1.0, label="t", commit=None, config_label=None,
                since_ms=None, skip_conversations=False,
            )
            run_dir = MODULE.capture(args)
            manifest = MODULE.json.loads((run_dir / "manifest.json").read_text())
        sources = {e["source"] for e in manifest["record_errors"]}
        self.assertEqual(sources, {"audit_detail", "conversation_export"})
        self.assertEqual(manifest["sources"]["audit"]["details"], 1)
        self.assertFalse(manifest["sources"]["audit"]["complete"])
        self.assertEqual(manifest["sources"]["conversations"]["exported"], 1)


if __name__ == "__main__":
    unittest.main()
