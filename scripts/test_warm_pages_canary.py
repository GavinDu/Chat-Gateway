import importlib.util
import unittest
from pathlib import Path

SPEC = importlib.util.spec_from_file_location(
    "warm_pages_canary", Path(__file__).with_name("warm-pages-canary.py")
)
canary = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(canary)


class WarmPagesCanaryJudgeTests(unittest.TestCase):
    def test_pass_requires_new_request_new_id_and_own_token(self):
        ok, reason = canary.judge(
            200,
            {
                "fresh_chat": True,
                "reset_method": "in_page_new_chat",
                "request_new_conversation": True,
                "page_leak": False,
                "leak_blocked": False,
                "pre_reset_conversation_id": "old",
                "post_submit_conversation_id": "new",
                "pre_submit_leftover_turns": 0,
                "post_response_user_turns": 1,
                "post_response_assistant_turns": 1,
            },
            "token-a",
            "token-a",
        )
        self.assertTrue(ok)
        self.assertEqual(reason, "ok")

    def test_reused_conversation_fails(self):
        ok, reason = canary.judge(
            200,
            {
                "fresh_chat": True,
                "request_new_conversation": True,
                "pre_reset_conversation_id": "same",
                "post_submit_conversation_id": "same",
                "pre_submit_leftover_turns": 0,
                "post_response_user_turns": 1,
                "post_response_assistant_turns": 1,
            },
            "token-a",
            "token-a",
        )
        self.assertFalse(ok)
        self.assertEqual(reason, "conversation_reused")

    def test_missing_request_proof_fails_an_in_page_reset(self):
        ok, reason = canary.judge(
            200,
            {
                "fresh_chat": True,
                "reset_method": "in_page_new_chat",
                "request_new_conversation": False,
                "pre_submit_leftover_turns": 0,
                "post_response_user_turns": 1,
                "post_response_assistant_turns": 1,
                "post_submit_conversation_id": "new",
            },
            "token-a",
            "token-a",
        )
        self.assertFalse(ok)
        self.assertEqual(reason, "request_not_new")

    def test_wrong_answer_token_fails(self):
        ok, reason = canary.judge(
            200,
            {
                "fresh_chat": True,
                "reset_method": "navigation",
                "pre_submit_leftover_turns": 0,
                "post_response_user_turns": 1,
                "post_response_assistant_turns": 1,
                "post_submit_conversation_id": "new",
            },
            "other",
            "token-a",
        )
        self.assertFalse(ok)
        self.assertEqual(reason, "answer_token")

    def test_rate_limit_is_not_scored_as_a_reset_failure(self):
        ok, reason = canary.judge(429, {"reset_method": "in_page_new_chat"})
        self.assertFalse(ok)
        self.assertEqual(reason, "rate_limit")

    def test_delivery_unknown_fails(self):
        ok, reason = canary.judge(424, {"page_leak": False})
        self.assertFalse(ok)
        self.assertEqual(reason, "delivery_unknown")

    def test_leftover_turns_before_submit_fail(self):
        ok, reason = canary.judge(
            200,
            {
                "fresh_chat": True,
                "reset_method": "in_page_new_chat",
                "request_new_conversation": True,
                "pre_submit_leftover_turns": 2,
                "post_response_user_turns": 1,
                "post_response_assistant_turns": 1,
                "post_submit_conversation_id": "new",
            },
            "token-a",
            "token-a",
        )
        self.assertFalse(ok)
        self.assertEqual(reason, "leftover_turns")

    def test_zero_turn_counts_after_a_reply_fail(self):
        ok, reason = canary.judge(
            200,
            {
                "fresh_chat": True,
                "reset_method": "navigation",
                "pre_submit_leftover_turns": 0,
                "post_response_user_turns": 0,
                "post_response_assistant_turns": 0,
                "post_submit_conversation_id": "new",
            },
            "token-a",
            "token-a",
        )
        self.assertFalse(ok)
        self.assertEqual(reason, "turn_probe_blind")


if __name__ == "__main__":
    unittest.main()
