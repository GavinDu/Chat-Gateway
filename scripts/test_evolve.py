import json
import unittest

import evolve


def row(rid, provider="metaai", prompt=10_000, duration=20_000, attempts=None, failures=(),
        nudged=False, tools=24, build="b1", t=0, wait=0, answered=True):
    return {
        "request_id": rid, "t": t, "build": build, "status": "completed", "http_status": 200,
        "answered": answered, "model": "auto", "kind": None, "provider": provider,
        "duration_ms": duration, "request_bytes": prompt, "response_bytes": 10,
        "prompt_bytes": prompt, "harness_version": 2,
        "attempts": attempts or [[provider, prompt]], "failures": [list(f) for f in failures],
        "tools_offered": tools, "tool_outcome": "calls", "tool_calls": 1, "nudged": nudged,
        "size_demoted": False, "refusal_demoted": False, "queue_ms": 0, "wait_ms": wait,
    }


class RowTests(unittest.TestCase):
    def test_rows_keep_numbers_and_tokens_but_never_text(self):
        summary = {"request_id": "abc", "started_at_ms": 5, "status": "completed", "answered": True,
                   "model": "auto", "request_kind": "Secret Words Here", "provider": "chatgpt",
                   "duration_ms": 9, "request_bytes": 100, "response_bytes": 7, "path": "/v1/chat/completions"}
        spans = [
            {"name": "attempt_dispatched", "provider": "chatgpt",
             "attrs": {"prompt_bytes": 90, "harness_version": 2, "queue_ms": 3, "prompt": "private prompt"}},
            {"name": "attempt_response", "attrs": {"content": "private reply", "content_bytes": 13}},
            {"name": "attempt_failed", "provider": "metaai",
             "attrs": {"stage": "first_stream_event", "reason": "provider_refused", "provider_error": "text"}},
            {"name": "tool_reply", "attrs": {"tools_offered": 24, "outcome": "calls", "calls": 1, "reason": "x"}},
            {"name": "tool_nudge", "attrs": {}},
            {"name": "availability_wait", "attrs": {"wait_ms": 4000, "reason": "busy"}},
        ]
        out = evolve.row_from(summary, spans, {"sha1": 0})
        text = json.dumps(out)
        self.assertNotIn("private", text)
        self.assertEqual(out["kind"], "other")
        self.assertEqual(out["build"], "sha1")
        self.assertEqual(out["attempts"], [["chatgpt", 90]])
        self.assertEqual(out["failures"], [["metaai", "first_stream_event", "provider_refused"]])
        self.assertTrue(out["nudged"])
        self.assertEqual((out["queue_ms"], out["wait_ms"]), (3, 4000))
        self.assertEqual(set(out), set(evolve.ROW_FIELDS))

    def test_build_is_the_newest_deployed_before_the_request(self):
        builds = {"a": 100, "b": 200}
        self.assertEqual(evolve.build_at(builds, 50), "unknown")
        self.assertEqual(evolve.build_at(builds, 150), "a")
        self.assertEqual(evolve.build_at(builds, 250), "b")

    def test_size_buckets(self):
        self.assertEqual(evolve.size_bucket(31_999), "under-32k")
        self.assertEqual(evolve.size_bucket(32_000), "32k-64k")
        self.assertEqual(evolve.size_bucket(80_000), "64k-plus")
        self.assertEqual(evolve.size_bucket(None), "unknown")


class DetectTests(unittest.TestCase):
    def kinds(self, rows):
        signals, judged = evolve.detect(rows, 5)
        return {(s["detector"], s["key"]) for s in signals}, judged

    def test_refusals_are_rated_per_provider_and_prompt_size(self):
        refused = [row(f"r{i}", prompt=70_000, attempts=[["metaai", 70_000], ["chatgpt", 70_000]],
                       failures=[("metaai", "first_stream_event", "provider_refused")], provider="chatgpt")
                   for i in range(2)]
        fine = [row(f"f{i}", prompt=70_000) for i in range(4)]
        kinds, judged = self.kinds(refused + fine)
        self.assertIn(("refusal_rate", "metaai/64k-plus"), kinds)
        self.assertIn(("refusal_rate", "metaai/64k-plus"), judged)

    def test_a_single_event_is_not_a_signal(self):
        refused = [row("r", prompt=70_000, attempts=[["metaai", 70_000], ["chatgpt", 70_000]],
                       failures=[("metaai", "first_stream_event", "provider_refused")], provider="chatgpt")]
        kinds, _ = self.kinds(refused + [row(f"f{i}", prompt=70_000) for i in range(4)])
        self.assertNotIn(("refusal_rate", "metaai/64k-plus"), kinds)

    def test_slow_turns_use_a_limit_per_prompt_size(self):
        slow = [row(f"s{i}", prompt=50_000, duration=90_000) for i in range(5)]
        quick = [row(f"q{i}", prompt=50_000, duration=60_000, provider="chatgpt") for i in range(5)]
        kinds, judged = self.kinds(slow + quick)
        self.assertIn(("slow_turns", "metaai/32k-64k"), kinds)
        self.assertNotIn(("slow_turns", "chatgpt/32k-64k"), kinds)
        self.assertIn(("slow_turns", "chatgpt/32k-64k"), judged)

    def test_nudges_failovers_and_waits(self):
        rows = [row(f"n{i}", nudged=i < 3, wait=20_000 if i < 2 else 0,
                    attempts=[["metaai", 1], ["chatgpt", 1]] if i < 2 else None) for i in range(10)]
        kinds, _ = self.kinds(rows)
        self.assertTrue({("nudge_rate", "metaai"), ("failover_rate", "all"),
                         ("availability_wait", "all")} <= kinds)
        quiet, judged = self.kinds([row(f"q{i}") for i in range(10)])
        self.assertEqual(quiet, set())
        self.assertIn(("nudge_rate", "metaai"), judged)

    def test_latency_regression_compares_the_latest_build_with_the_one_before(self):
        before = [row(f"a{i}", build="old", t=i, duration=10_000) for i in range(10)]
        after = [row(f"b{i}", build="new", t=100 + i, duration=20_000) for i in range(10)]
        kinds, _ = self.kinds(before + after)
        self.assertIn(("latency_regression", "metaai"), kinds)
        kinds, _ = self.kinds(before + [dict(r, duration_ms=10_500) for r in after])
        self.assertNotIn(("latency_regression", "metaai"), kinds)

    def test_problems_of_one_client_are_found_beside_healthy_traffic(self):
        healthy = [dict(row(f"o{i}"), client="opencode") for i in range(40)]
        hermes = [dict(row(f"h{i}"), client="hermes", tools_dropped=3 if i < 6 else 0,
                       tool_outcome="invalid" if i < 2 else "calls") for i in range(10)]
        private = [dict(row(f"p{i}"), client="acme-payroll", tools_dropped=3) for i in range(10)]
        kinds, judged = self.kinds(healthy + hermes + private)
        self.assertLessEqual({("client_tools_left_out", "hermes/metaai"),
                              ("client_invalid_calls", "hermes/metaai")}, kinds)
        self.assertIn(("client_tools_left_out", "opencode/metaai"), judged)
        self.assertNotIn(("client_tools_left_out", "opencode/metaai"), kinds)
        # The repository is public: an unknown client label stays private.
        self.assertIn(("client_tools_left_out", "other/metaai"), kinds)
        self.assertNotIn("acme", str(kinds))

    def test_audit_triage_requests_are_not_judged(self):
        rows = [dict(row(f"t{i}", nudged=True), kind="audit_triage") for i in range(10)]
        self.assertEqual(self.kinds(rows), (set(), set()))


class SelectJudgedRowsTests(unittest.TestCase):
    def test_few_current_rows_judges_whole_window_without_filing(self):
        window = [row(f"o{i}", build="old") for i in range(10)]
        current = [row(f"c{i}", build="new") for i in range(3)]
        judged, may_file = evolve.select_judged_rows(window, current, 5)
        self.assertIs(judged, window)
        self.assertFalse(may_file)

    def test_enough_current_rows_judges_current_rows_with_filing(self):
        window = [row(f"o{i}", build="old") for i in range(10)]
        current = [row(f"c{i}", build="new") for i in range(20)]
        judged, may_file = evolve.select_judged_rows(window, current, 5)
        self.assertIs(judged, current)
        self.assertTrue(may_file)

    def test_task_run_judges_whole_window_without_filing(self):
        window = [row(f"o{i}", build="old") for i in range(10)]
        current = [row(f"c{i}", build="new") for i in range(20)]
        judged, may_file = evolve.select_judged_rows(window, current, 5, task_run=True)
        self.assertIs(judged, window)
        self.assertFalse(may_file)


class VerifyTests(unittest.TestCase):
    def test_failure_issue_closes_only_after_quiet_days_under_real_traffic(self):
        day = 86_400_000
        issues = [{"number": 7, "body": "x <!-- finding:0123456789abcdef -->"}]
        findings = [{"fingerprint": "0123456789abcdef", "last_seen_ms": 0}]
        busy = [row(f"r{i}", t=day + i) for i in range(100)]
        self.assertEqual(evolve.stale_findings(issues, findings, busy, 8 * day, 7, 100), [(7, 0, 100)])
        self.assertEqual(evolve.stale_findings(issues, findings, busy, 6 * day, 7, 100), [])
        self.assertEqual(evolve.stale_findings(issues, findings, busy[:50], 8 * day, 7, 100), [])

    def test_issue_text_is_content_free(self):
        signal = evolve._signal("nudge_rate", "metaai", 0.3, 0.1, 10, 3, 1, "share", ["id-1"])
        body = evolve.signal_body(signal, "window")
        self.assertIn("<!-- signal:", body)
        self.assertEqual(evolve.signal_title(signal), "[auto-improvement] nudge_rate: metaai")
        self.assertIn("| `b1` | 2 | 50% |", evolve.summary_table([row("a"), row("b", answered=False)]))


if __name__ == "__main__":
    unittest.main()
