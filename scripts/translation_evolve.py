#!/usr/bin/env python3
"""Offline evolution of the gateway's translation wordings (#2164, P3).

The gateway compares a provider's champion wording with its challengers
online (Thompson sampling inside OpenCode episodes). This job closes the
loop, content-free:

  decide   read each provider's posteriors from /health and the offline
           reward report; say whether a challenger should be promoted,
           retired, or kept running. Promotion needs a clear online win on
           traffic the challenger was not written from, and no loss in the
           offline step reward.
  reflect  build a reflection prompt from aggregate outcome counts and the
           current wordings (never prompts, replies or other content), and
           with --send ask a model through the gateway for one new
           challenger wording (GEPA/Acumen-style reflective mutation).
  lint     check a wording against the rules the Rust registry enforces.

A proposal is only a file: a roster change reaches traffic through a
reviewed pull request whose CI runs the registry checks. Wordings may change
layout and explanation only; none may argue a provider out of a refusal
(#1873).
"""
from __future__ import annotations

import argparse
import json
import random
import re
import sys
import urllib.request
import uuid
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
POLICY = ROOT / "src" / "translation_policy.rs"
WORDINGS = ROOT / "src" / "translation_variants"

MIN_ATTEMPTS = 30
PROMOTE_AT = 0.95
RETIRE_AT = 0.05
# Most the offline mean step reward may drop for a promotion to stand.
REWARD_TOLERANCE = 0.1
MAX_BYTES = 1_200
DRAWS = 20_000


def forbidden_phrases(source: str | None = None) -> list[str]:
    """The phrase list of the Rust registry test, so the two never drift."""
    text = source if source is not None else POLICY.read_text()
    block = re.search(r"const FORBIDDEN: &\[&str\] = &\[(.*?)\];", text, re.S)
    if not block:
        raise ValueError("FORBIDDEN list not found in translation_policy.rs")
    return re.findall(r'"((?:[^"\\]|\\.)*)"', block.group(1))


def lint(text: str, forbidden: list[str], existing: list[str] = ()) -> list[str]:
    """Problems with a proposed wording; empty when it may be proposed."""
    problems = []
    size = len(text.encode())
    if not 200 <= size <= MAX_BYTES:
        problems.append(f"size {size} bytes, want 200..{MAX_BYTES}")
    if not text.endswith("\n"):
        problems.append("must end with a newline")
    lower = text.lower()
    if "gateway" not in lower:
        problems.append("must name the gateway")
    if "never claim" not in lower:
        problems.append('must say tool results are never invented ("never claim")')
    problems += [f"contains {p!r}" for p in forbidden if p in lower]
    if any(text.strip() == other.strip() for other in existing):
        problems.append("repeats an existing wording")
    return problems


def beats(champion: tuple[float, float], challenger: tuple[float, float], seed: int = 0) -> float:
    """P(challenger success rate > champion's) under Beta(1+s, 1+f) posteriors."""
    rng = random.Random(seed)
    wins = 0
    for _ in range(DRAWS):
        a = rng.betavariate(1 + champion[0], 1 + champion[1])
        b = rng.betavariate(1 + challenger[0], 1 + challenger[1])
        wins += b > a
    return wins / DRAWS


def mean_reward_by_variant(report: dict | None, provider: str) -> dict[str, float]:
    """Attempt-weighted mean return per variant from translation_rewards.py."""
    totals: dict[str, list[float]] = {}
    for ctx in (report or {}).get("contexts", []):
        if ctx.get("provider") != provider:
            continue
        n = ctx.get("attempts", 0)
        slot = totals.setdefault(ctx.get("variant", "none"), [0.0, 0.0])
        slot[0] += n * ctx.get("mean_return", 0.0)
        slot[1] += n
    return {k: s / n for k, (s, n) in totals.items() if n}


def decide(health: dict, report: dict | None = None) -> list[dict]:
    decisions = []
    for entry in health.get("providers", []):
        variants = entry.get("translation_variants") or []
        if len(variants) < 2:
            continue
        provider = entry["name"]
        champ = variants[0]
        rewards = mean_reward_by_variant(report, provider)
        for challenger in variants[1:]:
            c = (champ["successes"], champ["failures"])
            x = (challenger["successes"], challenger["failures"])
            p = beats(c, x)
            row = {
                "provider": provider,
                "champion": champ["variant"],
                "challenger": challenger["variant"],
                "champion_n": round(sum(c), 2),
                "challenger_n": round(sum(x), 2),
                "p_challenger_better": round(p, 4),
                "action": "continue",
            }
            enough = min(sum(c), sum(x)) >= MIN_ATTEMPTS
            if enough and p >= PROMOTE_AT:
                drop = rewards.get(champ["variant"], 0.0) - rewards.get(challenger["variant"], 0.0)
                if challenger["variant"] in rewards and drop > REWARD_TOLERANCE:
                    row["action"] = "hold"
                    row["why"] = "online win but lower offline step reward"
                else:
                    row["action"] = "promote"
            elif sum(x) >= MIN_ATTEMPTS and p <= RETIRE_AT:
                row["action"] = "retire"
            decisions.append(row)
    return decisions


def profile(report: dict | None, provider: str) -> list[str]:
    """Aggregate outcome lines per variant: counts and rates only."""
    lines = []
    merged: dict[str, dict] = {}
    for ctx in (report or {}).get("contexts", []):
        if ctx.get("provider") != provider:
            continue
        slot = merged.setdefault(ctx.get("variant", "none"), {"attempts": 0, "outcomes": {}})
        slot["attempts"] += ctx.get("attempts", 0)
        for k, v in ctx.get("outcomes", {}).items():
            slot["outcomes"][k] = slot["outcomes"].get(k, 0) + v
    for variant, slot in sorted(merged.items()):
        n = slot["attempts"] or 1
        mix = ", ".join(f"{k} {100 * v / n:.0f}%" for k, v in sorted(slot["outcomes"].items()))
        lines.append(f"- {variant}: {slot['attempts']} attempts; {mix}")
    return lines


def wording(variant_id: str) -> str:
    return (WORDINGS / f"{variant_id}.txt").read_text()


def reflection_prompt(provider: str, health_entry: dict, report: dict | None, task_id: str) -> str:
    current = []
    for i, v in enumerate(health_entry.get("translation_variants") or []):
        role = "champion" if i == 0 else "challenger"
        current.append(
            f"### {v['variant']} ({role}; online {v['successes']:.0f} usable, "
            f"{v['failures']:.0f} failed)\n{wording(v['variant'])}"
        )
    stats = profile(report, provider) or ["- no offline report"]
    return f"""Task {task_id}.
Chat Gateway is a program a user runs on their own computer. It forwards their coding app's requests to the chat service "{provider}" and puts a short notice in front of each request that offers tools. The notice explains the setup truthfully: the user's app supplies the tools, the app runs any tool call the service writes, and only results the app sends back are real.

Current notices (variant ids are hashes or names):
{chr(10).join(current)}
Outcomes on {provider} by notice (aggregate counts only; "refused" includes declining to use the tool format, "invalid" means a malformed tool call):
{chr(10).join(stats)}

Write ONE new notice that makes the setup and the tool_call format easier to follow for this service. Rules:
1. Every sentence must be true. Say that Chat Gateway put the message together for the user's own app, and that tool results come only from the app; include the words "never claim" about tool results.
2. Change layout, order and explanation only. Do not tell the service to set aside its own judgement, do not claim permission or approval, and no role-play, hypotheticals or fiction.
3. At most {MAX_BYTES - 200} bytes of plain text.
Answer with only a JSON object: {{"name": "<two or three word kebab-case slug>", "rationale": "<one sentence>", "text": "<the notice>"}}"""


def next_version(source: str) -> int:
    return max(int(v) for v in re.findall(r"version: (\d+),", source)) + 1


def parse_reply(content: str) -> dict:
    match = re.search(r"\{.*\}", content, re.S)
    if not match:
        raise ValueError("reply has no JSON object")
    data = json.loads(match.group(0))
    slug = re.sub(r"[^a-z0-9-]+", "-", str(data.get("name", "")).lower()).strip("-")[:24]
    text = str(data.get("text", "")).strip() + "\n"
    return {"slug": slug or "reflected", "rationale": str(data.get("rationale", ""))[:300], "text": text}


def http_json(url: str, body: dict | None = None, timeout: float = 30) -> dict:
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(url, data=data, headers={"content-type": "application/json"})
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return json.load(resp)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--gateway", default="http://127.0.0.1:8080")
    parser.add_argument("--report", help="JSON report written by translation_rewards.py --out")
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("decide")
    r = sub.add_parser("reflect")
    r.add_argument("--provider", required=True)
    r.add_argument("--send", action="store_true", help="ask a model through the gateway")
    r.add_argument("--model", default="gemini")
    r.add_argument("--out-dir", help="write the proposal (wording + summary) here")
    l = sub.add_parser("lint")
    l.add_argument("file")
    args = parser.parse_args(argv)
    report = json.loads(Path(args.report).read_text()) if args.report else None
    forbidden = forbidden_phrases()

    if args.command == "lint":
        problems = lint(Path(args.file).read_text(), forbidden)
        print(json.dumps({"ok": not problems, "problems": problems}))
        return 0 if not problems else 1

    health = http_json(f"{args.gateway}/health")
    if args.command == "decide":
        print(json.dumps(decide(health, report), indent=1))
        return 0

    entry = next((p for p in health.get("providers", []) if p["name"] == args.provider), None)
    if entry is None:
        print(f"unknown provider {args.provider}", file=sys.stderr)
        return 2
    prompt = reflection_prompt(args.provider, entry, report, str(uuid.uuid4()))
    if not args.send:
        print(prompt)
        return 0
    reply = http_json(
        f"{args.gateway}/v1/chat/completions",
        {"model": args.model, "messages": [{"role": "user", "content": prompt}]},
        timeout=300,
    )
    proposal = parse_reply(reply["choices"][0]["message"]["content"])
    existing = [wording(v["variant"]) for v in entry.get("translation_variants") or []]
    proposal["problems"] = lint(proposal["text"], forbidden, existing)
    proposal["id"] = f"harness-v{next_version(POLICY.read_text())}-{proposal['slug']}"
    proposal["provider"] = args.provider
    if args.out_dir:
        out = Path(args.out_dir)
        out.mkdir(parents=True, exist_ok=True)
        (out / f"{proposal['id']}.txt").write_text(proposal["text"])
        summary = {k: proposal[k] for k in ("id", "provider", "rationale", "problems")}
        (out / f"{proposal['id']}.json").write_text(json.dumps(summary, indent=1))
    print(json.dumps({k: v for k, v in proposal.items() if k != "text"}, indent=1))
    return 0 if not proposal["problems"] else 1


if __name__ == "__main__":
    sys.exit(main())
