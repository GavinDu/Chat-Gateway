import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(__file__))

import translation_rewards as tr  # noqa: E402


def span(seq, name, provider=None, span_id=None, **attrs):
    return {"seq": seq, "name": name, "provider": provider, "span_id": span_id, "attrs": attrs}


def failover_detail(headers=None):
    """metaai refuses, chatgpt is skipped, gemini answers with a tool call."""
    return {
        "request": {
            "request_id": "r1",
            "started_at_ms": 1_000,
            "request_bytes": 20_000,
            "request_kind": "primary",
            "request_headers": headers or {},
            "request_body": "never read",
        },
        "spans": [
            span(0, "tool_selection", offered=24),
            span(1, "attempt_dispatched", "metaai", "a1", prompt_bytes=24_000, harness_contract_sha256="cabbb450a950c8a3"),
            span(3, "first_stream_event_failed", "metaai", "a1"),
            span(4, "attempt_failed", "metaai", reason="provider_refused", stage="first_stream_event"),
            span(5, "attempt_failed", "chatgpt", reason="candidate_skipped", stage="candidate_admission"),
            span(6, "attempt_dispatched", "gemini", "a2", prompt_bytes=20_000, harness_contract_sha256="cabbb450a950c8a3"),
            span(8, "reducer_finished", "gemini", "a2", first_observed_ms=30_000),
            span(9, "attempt_response", "gemini", "a2", content_bytes=900, followed_up=False),
            span(10, "tool_reply", "gemini", "a2", outcome="calls", calls=1),
        ],
    }


class TurnRewardTest(unittest.TestCase):
    def test_failover_scores_each_dispatched_attempt(self):
        rows = tr.attempt_rewards(failover_detail())
        self.assertEqual([r["provider"] for r in rows], ["metaai", "gemini"])
        refused, answered = rows
        self.assertEqual(refused["outcome"], "provider_refused")
        self.assertEqual(refused["parts"]["answer"], tr.REFUSED)
        self.assertEqual(refused["parts"]["failover"], tr.PER_FAILOVER)
        self.assertAlmostEqual(refused["parts"]["size"], -0.12)
        self.assertEqual(answered["parts"]["answer"], tr.USABLE)
        self.assertAlmostEqual(answered["parts"]["latency"], -0.05)
        self.assertAlmostEqual(answered["reward"], 1.0 - 0.1 - 0.05)
        self.assertNotIn("failover", answered["parts"])
        self.assertEqual(answered["request_class"], "tool")
        self.assertEqual(answered["size_bucket"], "8-32k")
        self.assertEqual(answered["variant"], "cabbb450a950")

    def test_named_translation_variant_and_propensity_are_used(self):
        detail = failover_detail()
        detail["spans"][5]["attrs"].update(translation_variant="harness-v1-rules", variant_propensity=0.25)
        rows = tr.attempt_rewards(detail)
        self.assertEqual(rows[0]["variant"], "cabbb450a950")
        self.assertEqual(rows[1]["variant"], "harness-v1-rules")
        self.assertEqual(rows[1]["propensity"], 0.25)

    def test_failures_the_prompt_cannot_cause_are_masked(self):
        detail = failover_detail()
        detail["spans"][3]["attrs"]["reason"] = "session_expired"
        rows = tr.attempt_rewards(detail)
        self.assertTrue(rows[0]["masked"])
        self.assertIsNone(rows[0]["reward"])
        self.assertFalse(rows[1]["masked"])

    def test_nudges_follow_ups_and_unusable_answers_are_penalised(self):
        detail = {
            "request": {"request_id": "r2", "request_bytes": 1_000},
            "spans": [
                span(0, "tool_selection", offered=3),
                span(1, "attempt_dispatched", "metaai", "a"),
                span(2, "tool_nudge", "metaai", provider_tool_calls=0),
                span(3, "attempt_response", "metaai", "a", content_bytes=50, followed_up=True),
                span(4, "tool_reply", "metaai", "a", outcome="invalid", reason="bad_json"),
            ],
        }
        (row,) = tr.attempt_rewards(detail)
        self.assertEqual(row["parts"]["answer"], tr.REJECTED)
        self.assertAlmostEqual(row["parts"]["follow_up"], 2 * tr.PER_NUDGE)
        self.assertAlmostEqual(row["reward"], -1.1)

    def test_empty_plain_answer_is_no_reply(self):
        detail = {
            "request": {"request_id": "r3", "request_kind": "compaction"},
            "spans": [
                span(1, "attempt_dispatched", "gemini", "a"),
                span(2, "attempt_response", "gemini", "a", content_bytes=0),
            ],
        }
        (row,) = tr.attempt_rewards(detail)
        self.assertEqual(row["request_class"], "compaction")
        self.assertEqual(row["reward"], tr.NO_REPLY)

    def test_only_id_shaped_header_values_are_kept(self):
        rows = tr.attempt_rewards(failover_detail({"x-chat-gateway-episode-id": "ep-1.a:b"}))
        self.assertEqual(rows[0]["episode_id"], "ep-1.a:b")
        rows = tr.attempt_rewards(failover_detail({"x-chat-gateway-episode-id": "two words"}))
        self.assertIsNone(rows[0]["episode_id"])
        self.assertIsNone(tr._token("x" * 129))


class EpisodeAndTaskRewardTest(unittest.TestCase):
    def test_episode_reward(self):
        self.assertEqual(tr.episode_reward({"passed": True, "rounds": 1}), 3.0)
        self.assertEqual(tr.episode_reward({"passed": True, "rounds": 3}), 1.0)
        self.assertEqual(tr.episode_reward({"passed": False, "rounds": 4}), -3.0)
        self.assertEqual(tr.episode_reward({"passed": True, "guard_stop": True}), -3.0)
        self.assertAlmostEqual(
            tr.episode_reward({"passed": True, "rounds": 1, "tool_errors": 2, "opencode_steps": 30}),
            3.0 - 0.2 - 0.25,
        )

    def test_task_reward(self):
        self.assertEqual(tr.task_reward({"merged": True, "rebriefs": 0}, None), 2.0)
        self.assertEqual(tr.task_reward({"merged": True, "rebriefs": 2}, None), -2.0)
        self.assertEqual(tr.task_reward({"merged": False}, None), 0.0)
        self.assertEqual(tr.task_reward({"merged": True, "claude_tokens": 200}, 100), 0.0)
        self.assertEqual(tr.task_reward({"merged": True, "claude_tokens": 900}, 100), -1.0)

    def test_claude_tokens_read_usage_only_and_weight_cache_reads(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "t.jsonl")
            with open(path, "w") as handle:
                handle.write(json.dumps({"timestamp": "2026-12-25T00:00:01Z", "message": {
                    "content": "private", "usage": {"input_tokens": 10, "output_tokens": 5,
                                                    "cache_creation_input_tokens": 100,
                                                    "cache_read_input_tokens": 1000}}}) + "\n")
                handle.write("not json with \"usage\"\n")
            events = tr.claude_token_events([path])
        self.assertEqual(len(events), 1)
        at, tokens = events[0]
        self.assertEqual(tokens, 215.0)
        self.assertEqual(tr.tokens_between(events, at, at), 215.0)
        self.assertEqual(tr.tokens_between(events, at + 1, at + 2), 0)


class ReturnTest(unittest.TestCase):
    def test_returns_spread_episode_and_task_rewards_over_scored_attempts(self):
        rows = tr.attempt_rewards(failover_detail())
        episodes = [{"episode_id": "e1", "task_id": "t1", "started_ms": 500, "finished_ms": 2_000,
                     "passed": True, "rounds": 1}]
        tasks = [{"task_id": "t1", "merged": True, "rebriefs": 0}]
        tr.assign_episodes(rows, episodes)
        self.assertEqual({r["episode_id"] for r in rows}, {"e1"})
        report = tr.returns(rows, episodes, tasks)
        # Two scored attempts share R_ep = 3 and R_task = 2.
        self.assertAlmostEqual(rows[1]["return"], rows[1]["reward"] + 1.5 + 0.5)
        self.assertEqual(report["scored"], 2)
        self.assertEqual(report["episodes"][0]["attempts"], 2)
        gemini = [c for c in report["contexts"] if c["provider"] == "gemini"][0]
        self.assertEqual(gemini["outcomes"], {"usable": 1})

    def test_header_episode_wins_over_time_window(self):
        rows = tr.attempt_rewards(failover_detail({"x-chat-gateway-episode-id": "e2"}))
        episodes = [
            {"episode_id": "e1", "started_ms": 0, "finished_ms": 5_000},
            {"episode_id": "e2", "task_id": "t2", "started_ms": 9_000, "finished_ms": 9_500},
        ]
        tr.assign_episodes(rows, episodes)
        self.assertEqual({(r["episode_id"], r["task_id"]) for r in rows}, {("e2", "t2")})

    def test_masked_rows_get_no_return(self):
        detail = failover_detail()
        detail["spans"][3]["attrs"]["reason"] = "challenge"
        rows = tr.attempt_rewards(detail)
        report = tr.returns(rows, [], [])
        self.assertEqual(report["masked"], {"challenge": 1})
        self.assertNotIn("return", rows[0])


if __name__ == "__main__":
    unittest.main()
