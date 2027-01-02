import importlib.util
import unittest
from pathlib import Path

SPEC = importlib.util.spec_from_file_location(
    "warm_pages_canary", Path(__file__).with_name("warm-pages-canary.py")
)
canary = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(canary)


class WarmPagesCanaryJudgeTests(unittest.TestCase):
    def test_pass_requires_one_user_turn_and_no_page_leak(self):
        ok, reason = canary.judge(
            200,
            {
                "fresh_chat": True,
                "page_leak": False,
                "leak_suspected": False,
                "pre_submit_leftover_turns": 0,
                "post_response_user_turns": 1,
                "post_response_assistant_turns": 1,
                "page_reuse_count": 1,
                "pre_reset_conversation_id": "old",
                "post_submit_conversation_id": "new",
            },
        )
        self.assertTrue(ok)
        self.assertEqual(reason, "ok")

    def test_model_text_is_ignored_and_reused_conversation_fails(self):
        ok, reason = canary.judge(
            200,
            {
                "fresh_chat": True,
                "page_leak": False,
                "pre_submit_leftover_turns": 0,
                "post_response_user_turns": 1,
                "post_response_assistant_turns": 1,
                "pre_reset_conversation_id": "same",
                "post_submit_conversation_id": "same",
            },
        )
        self.assertFalse(ok)
        self.assertEqual(reason, "conversation_reused")

    def test_missing_post_submit_conversation_id_fails(self):
        ok, reason = canary.judge(
            200,
            {
                "fresh_chat": True,
                "page_leak": False,
                "pre_submit_leftover_turns": 0,
                "post_response_user_turns": 1,
                "post_response_assistant_turns": 1,
                "post_submit_conversation_id": None,
            },
        )
        self.assertFalse(ok)
        self.assertEqual(reason, "conversation_id_missing")

    def test_rate_limit_is_not_scored_as_a_reset_failure(self):
        ok, reason = canary.judge(429, {"reset_method": "in_page_new_chat"})
        self.assertFalse(ok)
        self.assertEqual(reason, "rate_limit")

    def test_delivery_unknown_fails(self):
        ok, reason = canary.judge(424, {"page_leak": False})
        self.assertFalse(ok)
        self.assertEqual(reason, "delivery_unknown")

    def test_extra_user_turn_fails(self):
        ok, reason = canary.judge(
            200,
            {
                "fresh_chat": True,
                "page_leak": False,
                "pre_submit_leftover_turns": 0,
                "post_response_user_turns": 2,
                "post_response_assistant_turns": 1,
            },
        )
        self.assertFalse(ok)
        self.assertEqual(reason, "user_turns")


if __name__ == "__main__":
    unittest.main()
