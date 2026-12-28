import unittest

import check_invariants as check

DOC = """
| Invariant | Test | Proves |
|---|---|---|
| safe-retry | `a_test` | x |
| resilience | `b_test` | y |
"""


class InvariantCheckTests(unittest.TestCase):
    def test_rows_are_read_and_headers_ignored(self):
        self.assertEqual(check.listed_tests(DOC), [("safe-retry", "a_test"), ("resilience", "b_test")])

    def test_missing_and_duplicate_tests_are_reported(self):
        found = check.problems(DOC, {"a_test": 2})
        self.assertEqual(
            found,
            ["safe-retry: test name `a_test` is not unique (2 definitions)", "resilience: test `b_test` does not exist"],
        )

    def test_present_tests_pass_and_an_empty_registry_fails(self):
        self.assertEqual(check.problems(DOC, {"a_test": 1, "b_test": 1}), [])
        self.assertEqual(check.problems("no table", {}), ["docs/INVARIANTS.md lists no tests"])


if __name__ == "__main__":
    unittest.main()
