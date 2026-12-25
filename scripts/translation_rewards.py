#!/usr/bin/env python3
"""Rewards for the gateway's per-provider translation policy (#2164).

The gateway translates each request into a provider prompt. This job scores
that translation from the gateway's own audit, at three levels:

* turn (one provider attempt): did the translated prompt get a usable answer;
* episode (one OpenCode step): did the step finish without extra rounds;
* task (one orchestrated change): did it merge without re-briefs, and how
  many orchestrator (Claude) tokens it took.

The return of an attempt is ``G = r + R_ep / n_ep + 0.5 * R_task / n_task``,
reported per context (provider, request class, prompt size) and per
translation variant (the harness contract hash until variants exist).

Output is content-free: counts, ids and numbers only. Request and response
bodies are fetched with the audit records but never read or written.
"""

from __future__ import annotations

import argparse
import glob
import json
import math
import statistics
import sys
import urllib.request
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone

# ------------------------------------------------------------ turn rewards

USABLE = 1.0
REFUSED = -1.0
NO_REPLY = -0.8
REJECTED = -0.5
PER_NUDGE = -0.3
PER_FAILOVER = -0.2
SIZE_WEIGHT = -0.1
SIZE_RATIO_CAP = 3.0
LATENCY_WEIGHT = -0.1
LATENCY_SCALE_MS = 60_000

# Failures the translation cannot cause: scored 0 and left out of the means.
# They belong to routing (#2163), not to the prompt.
MASKED = {
    "session_expired",
    "challenge",
    "provider_blocked",
    "backend_unavailable",
    "access_denied",
    "usage_limited",
    "provider_busy",
    "provider_failure",
    "asset_blocked",
    "send_disabled",
    "memory",
    "invalid_request",
    "model_not_found",
    "unclassified",
}
FAILURE_REWARD = {
    "provider_refused": REFUSED,
    "unsupported_output": NO_REPLY,
    "timeout": NO_REPLY,
    "delivery_unknown": NO_REPLY,
    "input_rejected": REJECTED,
    "document_denied": REJECTED,
}

SIZE_BUCKETS = ((8_000, "<8k"), (32_000, "8-32k"), (96_000, "32-96k"))


def size_bucket(prompt_bytes: int | None) -> str:
    if prompt_bytes is None:
        return "unknown"
    for limit, name in SIZE_BUCKETS:
        if prompt_bytes < limit:
            return name
    return ">96k"


def _token(value: object) -> str | None:
    """An id header value, or None when absent or not id-shaped."""
    if not isinstance(value, str) or not 0 < len(value) <= 128:
        return None
    if all(c.isalnum() or c in "._:-" for c in value):
        return value
    return None


def attempt_rewards(detail: dict) -> list[dict]:
    """Score each provider attempt of one audited chat request."""
    request = detail.get("request") or {}
    spans = sorted(detail.get("spans") or [], key=lambda s: s.get("seq", 0))
    headers = request.get("request_headers") or {}
    request_bytes = request.get("request_bytes") or 0
    tools_offered = 0
    attempts: list[dict] = []
    current: dict[str, dict] = {}
    for span in spans:
        name = span.get("name")
        attrs = span.get("attrs") or {}
        provider = span.get("provider")
        if name == "tool_selection":
            tools_offered = attrs.get("offered") or 0
            continue
        if name == "attempt_dispatched" and provider:
            attempt = {
                "request_id": request.get("request_id"),
                "started_ms": request.get("started_at_ms"),
                "episode_id": _token(headers.get("x-chat-gateway-episode-id")),
                "task_id": _token(headers.get("x-chat-gateway-task-id")),
                "provider": provider,
                "variant": attrs.get("translation_variant")
                or (attrs.get("harness_contract_sha256") or "none")[:12],
                "propensity": attrs.get("variant_propensity"),
                "prompt_bytes": attrs.get("prompt_bytes"),
                "outcome": None,
                "nudges": 0,
                "followed_up": False,
                "first_ms": None,
                "content_bytes": 0,
                "tool_outcome": None,
            }
            attempts.append(attempt)
            current[provider] = attempt
            continue
        attempt = current.get(provider) if provider else None
        if attempt is None:
            continue
        if name == "attempt_failed" and attempt["outcome"] is None:
            attempt["outcome"] = attrs.get("reason") or "unclassified"
        elif name == "reducer_finished":
            attempt["first_ms"] = attrs.get("first_observed_ms")
        elif name == "attempt_response":
            attempt["content_bytes"] = attrs.get("content_bytes") or 0
            attempt["followed_up"] = bool(attrs.get("followed_up"))
            if attempt["outcome"] is None:
                attempt["outcome"] = "answered"
        elif name == "tool_reply":
            attempt["tool_outcome"] = attrs.get("outcome")
        elif name == "tool_nudge":
            attempt["nudges"] += 1

    request_class = (
        "tool" if tools_offered else (request.get("request_kind") or "unspecified")
    )
    rows = []
    for index, attempt in enumerate(attempts):
        outcome = attempt["outcome"] or "unfinished"
        parts: dict[str, float] = {}
        masked = outcome in MASKED or outcome == "unfinished"
        if not masked:
            if outcome == "answered":
                tool = attempt["tool_outcome"]
                if tool in ("invalid", "declined"):
                    parts["answer"] = REJECTED
                elif attempt["content_bytes"] > 0 or tool == "calls":
                    parts["answer"] = USABLE
                else:
                    parts["answer"] = NO_REPLY
            else:
                parts["answer"] = FAILURE_REWARD.get(outcome, NO_REPLY)
                if index + 1 < len(attempts):
                    parts["failover"] = PER_FAILOVER
            follow_ups = attempt["nudges"] + int(attempt["followed_up"])
            if follow_ups:
                parts["follow_up"] = PER_NUDGE * follow_ups
            if attempt["prompt_bytes"] and request_bytes:
                ratio = min(attempt["prompt_bytes"] / request_bytes, SIZE_RATIO_CAP)
                parts["size"] = round(SIZE_WEIGHT * ratio, 4)
            if attempt["first_ms"] is not None:
                parts["latency"] = round(
                    LATENCY_WEIGHT * min(attempt["first_ms"] / LATENCY_SCALE_MS, 1.0), 4
                )
        rows.append(
            {
                "request_id": attempt["request_id"],
                "started_ms": attempt["started_ms"],
                "episode_id": attempt["episode_id"],
                "task_id": attempt["task_id"],
                "provider": attempt["provider"],
                "request_class": request_class,
                "size_bucket": size_bucket(attempt["prompt_bytes"]),
                "variant": attempt["variant"],
                "propensity": attempt["propensity"],
                "outcome": outcome,
                "masked": masked,
                "parts": parts,
                "reward": None if masked else round(sum(parts.values()), 4),
            }
        )
    return rows


# ---------------------------------------------------- episodes and tasks

EP_PASSED = 3.0
EP_PER_EXTRA_ROUND = -1.0
EP_FAILED = -3.0
EP_GUARD_STOP = -3.0
EP_PER_TOOL_ERROR = -0.1
EP_EFFICIENCY = -0.5
EP_STEP_BUDGET = 60

TASK_MERGED_CLEAN = 2.0
TASK_PER_REBRIEF = -1.0
TASK_TOKENS = -1.0
TASK_TOKEN_RATIO_CAP = 3.0
CACHE_READ_WEIGHT = 0.1


def episode_reward(episode: dict) -> float:
    """OpenCode autonomy for one step (one brief)."""
    if episode.get("guard_stop"):
        reward = EP_GUARD_STOP
    elif episode.get("passed"):
        rounds = max(int(episode.get("rounds") or 1), 1)
        reward = EP_PASSED + EP_PER_EXTRA_ROUND * (rounds - 1)
    else:
        reward = EP_FAILED
    reward += EP_PER_TOOL_ERROR * int(episode.get("tool_errors") or 0)
    budget = episode.get("step_budget") or EP_STEP_BUDGET
    steps = int(episode.get("opencode_steps") or 0)
    reward += EP_EFFICIENCY * min(steps / budget, 1.0)
    return round(reward, 4)


def task_reward(task: dict, median_tokens: float | None) -> float:
    """Orchestrator cost for one change: merge, re-briefs, Claude tokens."""
    rebriefs = int(task.get("rebriefs") or 0)
    reward = TASK_MERGED_CLEAN if task.get("merged") and rebriefs == 0 else 0.0
    reward += TASK_PER_REBRIEF * rebriefs
    tokens = task.get("claude_tokens")
    if tokens is not None and median_tokens:
        reward += TASK_TOKENS * min(tokens / median_tokens, TASK_TOKEN_RATIO_CAP)
    return round(reward, 4)


def _ms(value: str | None) -> int | None:
    if not value:
        return None
    try:
        parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
    except ValueError:
        return None
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=timezone.utc)
    return int(parsed.timestamp() * 1000)


def claude_token_events(paths: list[str]) -> list[tuple[int, float]]:
    """(time_ms, weighted tokens) per orchestrator reply; usage fields only."""
    events = []
    for path in paths:
        with open(path, encoding="utf-8", errors="replace") as handle:
            for line in handle:
                if '"usage"' not in line:
                    continue
                try:
                    entry = json.loads(line)
                except ValueError:
                    continue
                usage = (entry.get("message") or {}).get("usage") or {}
                at = _ms(entry.get("timestamp"))
                if not usage or at is None:
                    continue
                tokens = (
                    (usage.get("input_tokens") or 0)
                    + (usage.get("output_tokens") or 0)
                    + (usage.get("cache_creation_input_tokens") or 0)
                    + CACHE_READ_WEIGHT * (usage.get("cache_read_input_tokens") or 0)
                )
                events.append((at, tokens))
    events.sort()
    return events


def tokens_between(events: list[tuple[int, float]], start: int, end: int) -> float:
    return round(sum(t for at, t in events if start <= at <= end), 1)


# ------------------------------------------------------------------ joins


def assign_episodes(rows: list[dict], episodes: list[dict]) -> None:
    """Attach episode and task ids: header first, else the episode's time
    window (one OpenCode worker runs at a time)."""
    windows = sorted(
        (e for e in episodes if e.get("started_ms") and e.get("finished_ms")),
        key=lambda e: e["started_ms"],
    )
    by_id = {e["episode_id"]: e for e in episodes if e.get("episode_id")}
    for row in rows:
        episode = by_id.get(row.get("episode_id") or "")
        if episode is None and row.get("started_ms"):
            for candidate in windows:
                if candidate["started_ms"] <= row["started_ms"] <= candidate["finished_ms"]:
                    episode = candidate
                    break
        if episode is not None:
            row["episode_id"] = episode["episode_id"]
            row["task_id"] = row.get("task_id") or episode.get("task_id")


def returns(rows: list[dict], episodes: list[dict], tasks: list[dict]) -> dict:
    """Fill each scored row's return G and summarise per context/variant."""
    ep_reward = {e["episode_id"]: episode_reward(e) for e in episodes if e.get("episode_id")}
    token_values = [t["claude_tokens"] for t in tasks if t.get("claude_tokens")]
    median_tokens = statistics.median(token_values) if token_values else None
    task_rewards = {t["task_id"]: task_reward(t, median_tokens) for t in tasks if t.get("task_id")}
    scored = [r for r in rows if not r["masked"]]
    per_episode = defaultdict(int)
    per_task = defaultdict(int)
    for row in scored:
        if row.get("episode_id") in ep_reward:
            per_episode[row["episode_id"]] += 1
        if row.get("task_id") in task_rewards:
            per_task[row["task_id"]] += 1
    for row in scored:
        g = row["reward"]
        if row.get("episode_id") in ep_reward:
            g += ep_reward[row["episode_id"]] / per_episode[row["episode_id"]]
        if row.get("task_id") in task_rewards:
            g += 0.5 * task_rewards[row["task_id"]] / per_task[row["task_id"]]
        row["return"] = round(g, 4)

    groups: dict[tuple, list[dict]] = defaultdict(list)
    for row in scored:
        groups[(row["provider"], row["request_class"], row["size_bucket"], row["variant"])].append(row)
    contexts = []
    for (provider, request_class, bucket, variant), members in sorted(groups.items()):
        rewards = [m["reward"] for m in members]
        gs = [m["return"] for m in members]
        outcomes = defaultdict(int)
        for m in members:
            outcomes[m["outcome"] if m["outcome"] != "answered" else (m["parts"].get("answer") == USABLE and "usable" or "unusable")] += 1
        contexts.append(
            {
                "provider": provider,
                "request_class": request_class,
                "size_bucket": bucket,
                "variant": variant,
                "attempts": len(members),
                "mean_reward": round(statistics.fmean(rewards), 3),
                "mean_return": round(statistics.fmean(gs), 3),
                "stderr_return": round(statistics.stdev(gs) / math.sqrt(len(gs)), 3) if len(gs) > 1 else None,
                "outcomes": dict(sorted(outcomes.items())),
            }
        )
    masked = defaultdict(int)
    for row in rows:
        if row["masked"]:
            masked[row["outcome"]] += 1
    return {
        "attempts": len(rows),
        "scored": len(scored),
        "masked": dict(sorted(masked.items())),
        "contexts": contexts,
        "episodes": [
            {"episode_id": e["episode_id"], "task_id": e.get("task_id"), "reward": ep_reward[e["episode_id"]],
             "attempts": per_episode.get(e["episode_id"], 0)}
            for e in episodes if e.get("episode_id")
        ],
        "tasks": [
            {"task_id": t["task_id"], "reward": task_rewards[t["task_id"]], "claude_tokens": t.get("claude_tokens"),
             "rebriefs": t.get("rebriefs"), "merged": t.get("merged")}
            for t in tasks if t.get("task_id")
        ],
        "median_claude_tokens": median_tokens,
    }


# ------------------------------------------------------------------ input


def fetch_audit(base: str, since_ms: int | None, workers: int = 8) -> list[dict]:
    def get(path: str) -> dict:
        with urllib.request.urlopen(base.rstrip("/") + path, timeout=60) as response:
            return json.load(response)

    listed, offset = [], 0
    while True:
        query = f"/v1/audit/requests?limit=500&offset={offset}&path=/v1/chat/completions"
        if since_ms:
            query += f"&since_ms={since_ms}"
        page = get(query).get("requests") or []
        listed += page
        offset += len(page)
        if len(page) < 500:
            break
    with ThreadPoolExecutor(workers) as pool:
        details = list(pool.map(lambda r: get("/v1/audit/requests/" + r["request_id"]), listed))
    # Keep only what scoring needs; bodies are dropped here.
    for detail in details:
        request = detail.get("request") or {}
        for key in ("request_body", "response_body", "response_text", "response_errors"):
            request.pop(key, None)
        for span in detail.get("spans") or []:
            attrs = span.get("attrs") or {}
            attrs.pop("prompt", None)
            attrs.pop("content", None)
    return details


def read_jsonl(path: str | None) -> list[dict]:
    if not path:
        return []
    with open(path, encoding="utf-8") as handle:
        return [json.loads(line) for line in handle if line.strip()]


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--gateway", default="http://127.0.0.1:8080")
    parser.add_argument("--since-hours", type=float, default=None)
    parser.add_argument("--episodes", help="JSONL written by the OpenCode step runner")
    parser.add_argument("--tasks", help="JSONL of orchestrated changes")
    parser.add_argument(
        "--claude-transcripts",
        action="append",
        default=[],
        help="glob of orchestrator transcripts; only usage fields are read",
    )
    parser.add_argument("--out", help="write the full report (JSON) here")
    args = parser.parse_args(argv)

    since_ms = None
    if args.since_hours:
        since_ms = int((datetime.now(timezone.utc).timestamp() - args.since_hours * 3600) * 1000)
    details = fetch_audit(args.gateway, since_ms)
    rows = [row for detail in details for row in attempt_rewards(detail)]
    episodes = read_jsonl(args.episodes)
    tasks = read_jsonl(args.tasks)
    paths = sorted({p for pattern in args.claude_transcripts for p in glob.glob(pattern)})
    if paths:
        events = claude_token_events(paths)
        for task in tasks:
            if task.get("claude_tokens") is None and task.get("started_ms") and task.get("finished_ms"):
                task["claude_tokens"] = tokens_between(events, task["started_ms"], task["finished_ms"])
    assign_episodes(rows, episodes)
    report = returns(rows, episodes, tasks)
    if args.out:
        with open(args.out, "w", encoding="utf-8") as handle:
            json.dump(report, handle, indent=1)
    print(f"attempts {report['attempts']}  scored {report['scored']}  masked {sum(report['masked'].values())}")
    print(f"{'provider':9} {'class':11} {'size':7} {'variant':12} {'n':>5} {'r':>6} {'G':>6}")
    for c in sorted(report["contexts"], key=lambda c: -c["attempts"]):
        if c["attempts"] >= 5:
            print(f"{c['provider']:9} {c['request_class']:11} {c['size_bucket']:7} {c['variant']:12} "
                  f"{c['attempts']:5} {c['mean_reward']:6.2f} {c['mean_return']:6.2f}")
    if report["episodes"]:
        values = [e["reward"] for e in report["episodes"]]
        print(f"episodes {len(values)}  mean R_ep {statistics.fmean(values):.2f}")
    if report["tasks"]:
        values = [t["reward"] for t in report["tasks"]]
        print(f"tasks {len(values)}  mean R_task {statistics.fmean(values):.2f}  "
              f"median Claude tokens {report['median_claude_tokens']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
