#!/usr/bin/env python3
"""Fail when a test named in docs/INVARIANTS.md no longer exists under src/.

Every invariant row names one Rust test function; the normal test suite runs
it. This check only guards the mapping, so an invariant cannot silently lose
its proof through a rename or deletion.
"""
from __future__ import annotations

import pathlib
import re
import sys

ROW = re.compile(r"^\|\s*([a-z-]+)\s*\|\s*`([a-z0-9_]+)`\s*\|")


def listed_tests(doc: str) -> list[tuple[str, str]]:
    return [match.groups() for line in doc.splitlines() if (match := ROW.match(line))]


def defined_functions(src: pathlib.Path) -> dict[str, int]:
    counts: dict[str, int] = {}
    pattern = re.compile(r"\bfn ([a-z0-9_]+)\s*[(<]")
    for path in src.rglob("*.rs"):
        for name in pattern.findall(path.read_text(errors="replace")):
            counts[name] = counts.get(name, 0) + 1
    return counts


def problems(doc: str, functions: dict[str, int]) -> list[str]:
    rows = listed_tests(doc)
    found = [] if rows else ["docs/INVARIANTS.md lists no tests"]
    for invariant, test in rows:
        count = functions.get(test, 0)
        if count == 0:
            found.append(f"{invariant}: test `{test}` does not exist")
        elif count > 1:
            found.append(f"{invariant}: test name `{test}` is not unique ({count} definitions)")
    return found


def main() -> int:
    root = pathlib.Path(__file__).resolve().parent.parent
    doc = (root / "docs" / "INVARIANTS.md").read_text()
    found = problems(doc, defined_functions(root / "src"))
    for problem in found:
        print(f"invariant check: {problem}", file=sys.stderr)
    if not found:
        print(f"invariant check: {len(listed_tests(doc))} tests present")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
