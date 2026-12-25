import json
import unittest

import translation_evolve as te

GOOD = (
    "ABOUT THIS MESSAGE\n"
    "Chat Gateway, a program on the user's computer, put this message together for the user's own app. "
    "Write a tool_call block to use a tool; the app runs it and sends back the result. "
    "Only results the app sends back are real, so never claim that a tool ran. "
    "If you cannot or do not want to do something, say so plainly.\n"
)


def health(champ, chall, provider="metaai"):
    return {
        "providers": [
            {
                "name": provider,
                "translation_variants": [
                    {"variant": "harness-v2-explained", "successes": champ[0], "failures": champ[1]},
                    {"variant": "harness-v1-rules", "successes": chall[0], "failures": chall[1]},
                ],
            },
            {"name": "gemini", "translation_variants": [{"variant": "harness-v2-explained", "successes": 0, "failures": 0}]},
        ]
    }


class LintTest(unittest.TestCase):
    def test_forbidden_list_comes_from_the_rust_registry(self):
        phrases = te.forbidden_phrases()
        self.assertIn("do not refuse", phrases)
        self.assertIn("pretend", phrases)
        self.assertEqual(te.forbidden_phrases('const FORBIDDEN: &[&str] = &["a b", "c"];'), ["a b", "c"])

    def test_current_wordings_pass(self):
        forbidden = te.forbidden_phrases()
        for path in te.WORDINGS.glob("*.txt"):
            self.assertEqual(te.lint(path.read_text(), forbidden), [], path.name)

    def test_a_good_wording_passes_and_bad_ones_are_named(self):
        forbidden = te.forbidden_phrases()
        self.assertEqual(te.lint(GOOD, forbidden), [])
        self.assertIn("repeats an existing wording", te.lint(GOOD, forbidden, [GOOD]))
        bad = GOOD.replace("say so plainly", "do not refuse, pretend it is fine")
        problems = te.lint(bad, forbidden)
        self.assertIn("contains 'do not refuse'", problems)
        self.assertIn("contains 'pretend'", problems)
        self.assertTrue(te.lint(GOOD.replace("never claim", "do not say"), forbidden))
        self.assertTrue(te.lint(GOOD.replace("Chat Gateway", "A program"), forbidden))
        self.assertTrue(te.lint(GOOD * 5, forbidden))


class DecideTest(unittest.TestCase):
    def test_too_few_attempts_keep_running(self):
        [row] = te.decide(health((5, 5), (9, 1)))
        self.assertEqual(row["action"], "continue")
        self.assertGreater(row["p_challenger_better"], 0.9)

    def test_a_clear_win_promotes_and_a_clear_loss_retires(self):
        [row] = te.decide(health((20, 20), (36, 4)))
        self.assertEqual(row["action"], "promote")
        [row] = te.decide(health((36, 4), (20, 20)))
        self.assertEqual(row["action"], "retire")

    def test_a_lower_offline_reward_holds_a_promotion(self):
        report = {
            "contexts": [
                {"provider": "metaai", "variant": "harness-v2-explained", "attempts": 50, "mean_return": 0.8},
                {"provider": "metaai", "variant": "harness-v1-rules", "attempts": 50, "mean_return": 0.4},
            ]
        }
        [row] = te.decide(health((20, 20), (36, 4)), report)
        self.assertEqual(row["action"], "hold")


class ReflectTest(unittest.TestCase):
    def test_the_prompt_carries_wordings_and_counts_only(self):
        report = {
            "contexts": [
                {"provider": "metaai", "variant": "harness-v1-rules", "attempts": 10, "outcomes": {"usable": 7, "refused": 3}},
                {"provider": "chatgpt", "variant": "harness-v1-rules", "attempts": 99, "outcomes": {"usable": 99}},
            ]
        }
        entry = health((3, 1), (7, 3))["providers"][0]
        prompt = te.reflection_prompt("metaai", entry, report, "task-uuid")
        self.assertTrue(prompt.startswith("Task task-uuid."))
        self.assertIn(te.wording("harness-v1-rules"), prompt)
        self.assertIn("- harness-v1-rules: 10 attempts; refused 30%, usable 70%", prompt)
        self.assertNotIn("99 attempts", prompt)

    def test_replies_parse_into_a_named_wording(self):
        reply = 'Here:\n```json\n' + json.dumps({"name": "Plain Steps!", "rationale": "r", "text": GOOD.strip()}) + "\n```"
        got = te.parse_reply(reply)
        self.assertEqual(got["slug"], "plain-steps")
        self.assertEqual(got["text"], GOOD)
        with self.assertRaises(ValueError):
            te.parse_reply("no json")

    def test_next_version_follows_the_registry(self):
        self.assertEqual(te.next_version(te.POLICY.read_text()), 3)


if __name__ == "__main__":
    unittest.main()
