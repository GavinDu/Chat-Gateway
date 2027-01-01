#!/usr/bin/env python3
"""Self-improvement loop from real traffic: collect, detect, evaluate, verify.

`audit_triage.py` turns recurring *failures* into issues. This script covers
what failures miss: how well and how fast the gateway serves real work, and
whether the problems already filed are still happening.

1. Collect: every finished chat request becomes one content-free row (sizes,
   times, routing, tool outcome, failure reasons, deployed build), appended
   to an owner-only file. Prompt and reply text never leave the gateway.
2. Detect: quality and speed signals over those rows, such as refusals by
   prompt size, slow turns, nudges, failovers, waits, and regressions
   between builds.
3. Evaluate: rank signals by impact (requests affected, seconds lost).
4. Verify: a filed signal that no longer fires on the current build, or an
   `auto-detected` failure that has stopped recurring under real traffic, is
   closed with the numbers that show it.

Fixes themselves go through the normal pull-request workflow. The default
is a dry run that prints the report; --file updates GitHub.

A problem of how Hermes Agent works, rather than of the gateway, is handed to
`hermes_evolve.py`, which uses the same rows (#2331).
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import statistics
import subprocess
import sys
import time
import urllib.parse
import urllib.request
from datetime import datetime, timezone

import hermes_evolve

LABEL = "auto-improvement"
FAILURE_LABEL = "auto-detected"
SAFE_TOKEN = re.compile(r"^[a-z0-9_.:/-]{0,80}$")
CHAT_PATH = "/v1/chat/completions"
SIZE_BUCKETS = ((32_000, "under-32k"), (64_000, "32k-64k"), (None, "64k-plus"))
# Seconds a successful turn may take before it counts as slow, by prompt size.
SLOW_SECONDS = {"under-32k": 45, "32k-64k": 75, "64k-plus": 120}
ROW_FIELDS = (
    "request_id", "t", "build", "status", "http_status", "answered", "model",
    "kind", "provider", "duration_ms", "request_bytes", "response_bytes",
    "prompt_bytes", "harness_version", "attempts", "failures", "tools_offered",
    "tool_outcome", "tool_calls", "nudged", "size_demoted", "refusal_demoted",
    "queue_ms", "wait_ms", "client", "session", "tools_dropped", "history_omitted",
)
# The loop's own requests (#2333) are never part of what it measures.
OWN_KINDS = ("audit_triage", "self_improvement", "provider_diagnose")
# Client labels that may stand in a public issue; any other is "other".
PUBLIC_CLIENTS = ("hermes", "opencode")


def safe(value) -> str:
    if value is None:
        return "-"
    if isinstance(value, (bool, int, float)):
        return str(value)
    if isinstance(value, str) and SAFE_TOKEN.match(value):
        return value or "-"
    return "other"


def token(value):
    """Keep a value only if it is a fixed-vocabulary token or a number."""
    if value is None or isinstance(value, (bool, int, float)):
        return value
    return safe(value)


def count(value) -> int:
    return value if isinstance(value, int) and not isinstance(value, bool) else 0


def size_bucket(prompt_bytes) -> str:
    if not isinstance(prompt_bytes, int):
        return "unknown"
    for limit, name in SIZE_BUCKETS:
        if limit is None or prompt_bytes < limit:
            return name
    return "unknown"


def build_at(builds, t_ms) -> str:
    """The build that served a request: the newest one deployed before it."""
    chosen = "unknown"
    for sha, since in sorted(builds.items(), key=lambda item: item[1]):
        if since <= t_ms:
            chosen = sha
    return chosen


# ------------------------------------------------------------------ collect


def row_from(summary: dict, spans: list, builds: dict) -> dict:
    """One content-free row. Only numbers and fixed-vocabulary tokens."""
    attempts, failures = [], []
    row = {
        "request_id": safe(summary.get("request_id")),
        "t": summary.get("started_at_ms"),
        "build": build_at(builds, summary.get("started_at_ms") or 0),
        "status": token(summary.get("status")),
        "http_status": summary.get("http_status"),
        "answered": summary.get("answered"),
        "model": token(summary.get("model")),
        "kind": token(summary.get("request_kind")),
        "provider": token(summary.get("provider")),
        "duration_ms": summary.get("duration_ms"),
        "request_bytes": summary.get("request_bytes"),
        "response_bytes": summary.get("response_bytes"),
        "prompt_bytes": None, "harness_version": None, "tools_offered": None,
        "tool_outcome": None, "tool_calls": None, "nudged": False,
        "size_demoted": False, "refusal_demoted": False, "queue_ms": 0, "wait_ms": 0,
        "client": safe(summary["client"]) if summary.get("client") else None,
        "session": hermes_evolve.session_key(summary["session"]) if summary.get("session") else None,
        "tools_dropped": 0, "history_omitted": 0,
    }
    for span in spans:
        name, attrs = span.get("name"), span.get("attrs") or {}
        provider = token(span.get("provider"))
        if name == "attempt_dispatched":
            attempts.append([provider, attrs.get("prompt_bytes")])
            if row["prompt_bytes"] is None:
                row["prompt_bytes"] = attrs.get("prompt_bytes")
                row["harness_version"] = attrs.get("harness_version")
            row["queue_ms"] += attrs.get("queue_ms") or 0
        elif name == "attempt_failed" and attrs.get("reason"):
            failures.append([provider, token(attrs.get("stage")), token(attrs.get("reason"))])
        elif name == "tool_reply":
            row["tools_offered"] = attrs.get("tools_offered")
            row["tool_outcome"] = token(attrs.get("outcome"))
            row["tool_calls"] = attrs.get("calls")
        elif name == "tool_catalog_fitted":
            row["tools_dropped"] = max(row["tools_dropped"], count(attrs.get("dropped")))
        elif name == "tool_selection":
            row["tools_dropped"] = max(row["tools_dropped"], count(attrs.get("over_budget")))
        elif name == "prompt_fitted":
            row["history_omitted"] = max(row["history_omitted"], count(attrs.get("omitted_messages")))
        elif name == "tool_nudge":
            row["nudged"] = True
        elif name == "prompt_size_routing":
            row["size_demoted"] = True
        elif name == "refusal_routing":
            row["refusal_demoted"] = True
        elif name == "availability_wait":
            row["wait_ms"] += attrs.get("wait_ms") or 0
    row["attempts"] = attempts
    row["failures"] = failures
    return {key: row[key] for key in ROW_FIELDS}


# ------------------------------------------------------------------- detect


def _median(values):
    return statistics.median(values) if values else None


def _signal(detector, key, value, threshold, n, affected, cost, unit, samples):
    return {
        "fingerprint": hashlib.sha256(f"{detector}|{key}".encode()).hexdigest()[:16],
        "detector": detector, "key": key, "value": round(value, 3),
        "threshold": threshold, "n": n, "affected": affected,
        "impact": round(affected * cost, 1), "unit": unit, "samples": samples[:5],
    }


def chat_rows(rows):
    return [r for r in rows if r.get("status") != "in_flight" and r.get("kind") not in OWN_KINDS]


def attempt_outcomes(rows):
    """(provider, bucket) -> list of (request_id, refused)."""
    out = {}
    for r in rows:
        refused_by = {f[0] for f in r["failures"] if f[2] == "provider_refused"}
        for provider, prompt_bytes in r["attempts"]:
            out.setdefault((provider, size_bucket(prompt_bytes)), []).append(
                (r["request_id"], provider in refused_by))
    return out


def detect(rows, min_n=5):
    """All signals that fire on these rows, most impact first, plus the
    detector keys that had enough data to judge (for verification)."""
    rows = chat_rows(rows)
    signals, judged = [], set()

    for (provider, bucket), outcomes in attempt_outcomes(rows).items():
        key = f"{provider}/{bucket}"
        if len(outcomes) < min_n:
            continue
        judged.add(("refusal_rate", key))
        refused = [rid for rid, bad in outcomes if bad]
        rate = len(refused) / len(outcomes)
        if rate >= 0.2:
            signals.append(_signal("refusal_rate", key, rate, 0.2, len(outcomes),
                                   len(refused), 60, "share of attempts refused", refused))

    served = {}
    for r in rows:
        if r.get("answered") and len(r["attempts"]) == 1 and r.get("duration_ms"):
            served.setdefault((r["provider"], size_bucket(r["prompt_bytes"])), []).append(r)
    for (provider, bucket), group in served.items():
        if bucket not in SLOW_SECONDS or len(group) < min_n:
            continue
        key = f"{provider}/{bucket}"
        judged.add(("slow_turns", key))
        limit = SLOW_SECONDS[bucket]
        median_s = _median([r["duration_ms"] / 1000 for r in group])
        slow = [r for r in group if r["duration_ms"] / 1000 > limit]
        if median_s > limit:
            excess = sum(r["duration_ms"] / 1000 - limit for r in slow)
            signals.append(_signal("slow_turns", key, median_s, limit, len(group), len(slow),
                                   excess / max(len(slow), 1) / 60, "median seconds",
                                   [r["request_id"] for r in slow]))

    tool_turns = {}
    for r in rows:
        if r.get("tools_offered"):
            tool_turns.setdefault(r["provider"], []).append(r)
    for provider, group in tool_turns.items():
        if len(group) < 2 * min_n:
            continue
        judged.add(("nudge_rate", provider))
        nudged = [r["request_id"] for r in group if r["nudged"]]
        rate = len(nudged) / len(group)
        if rate >= 0.1:
            signals.append(_signal("nudge_rate", provider, rate, 0.1, len(group), len(nudged),
                                   1, "share of tool turns nudged", nudged))

    if len(rows) >= 2 * min_n:
        judged.add(("failover_rate", "all"))
        moved = [r["request_id"] for r in rows if len(r["attempts"]) > 1]
        rate = len(moved) / len(rows)
        if rate >= 0.15:
            signals.append(_signal("failover_rate", "all", rate, 0.15, len(rows), len(moved),
                                   1, "share of requests needing another provider", moved))
        judged.add(("availability_wait", "all"))
        waited = [r for r in rows if r["wait_ms"] > 0]
        median_wait = _median([r["wait_ms"] / 1000 for r in waited]) or 0
        if len(waited) / len(rows) >= 0.1 and median_wait >= 10:
            signals.append(_signal("availability_wait", "all", median_wait, 10, len(rows),
                                   len(waited), median_wait / 60, "median seconds waited",
                                   [r["request_id"] for r in waited]))

    signals += client_signals(rows, min_n * 2, judged)
    signals += regressions(rows, min_n * 2, judged)
    # One event is an anecdote, not a pattern.
    signals = [s for s in signals if s["affected"] >= 2]
    signals.sort(key=lambda s: -s["impact"])
    return signals, judged


# Problems that only some clients have and the average hides (#2336):
# detector, the turns it affects, threshold, unit.
CLIENT_DETECTORS = (
    ("client_invalid_calls", lambda r: r.get("tool_outcome") == "invalid", 0.1,
     "share of tool turns whose tool call could not be used"),
    ("client_tools_left_out", lambda r: count(r.get("tools_dropped")) > 0, 0.2,
     "share of tool turns in which the model did not see all of the client's tools"),
    ("client_history_left_out", lambda r: count(r.get("history_omitted")) > 0, 0.3,
     "share of tool turns sent without part of the conversation"),
)


def client_signals(rows, min_n, judged):
    groups = {}
    for r in rows:
        if r.get("client") and r.get("tools_offered"):
            client = r["client"] if r["client"] in PUBLIC_CLIENTS else "other"
            groups.setdefault(f"{client}/{r['provider']}", []).append(r)
    out = []
    for key, group in groups.items():
        if len(group) < min_n:
            continue
        for detector, affects, threshold, unit in CLIENT_DETECTORS:
            judged.add((detector, key))
            hit = [r["request_id"] for r in group if affects(r)]
            rate = len(hit) / len(group)
            if rate >= threshold:
                out.append(_signal(detector, key, rate, threshold, len(group), len(hit), 1, unit, hit))
    return out


def seconds_per_kb(group):
    return _median([r["duration_ms"] / max(r["prompt_bytes"], 1) for r in group])


def regressions(rows, min_n, judged):
    """Per provider: seconds per KB of prompt, latest build against the one before."""
    order = []
    for r in sorted(rows, key=lambda r: r["t"] or 0):
        if r["build"] not in order:
            order.append(r["build"])
    if len(order) < 2:
        return []
    by = {}
    for r in rows:
        if r.get("answered") and len(r["attempts"]) == 1 and r.get("duration_ms") and r.get("prompt_bytes"):
            by.setdefault((r["provider"], r["build"]), []).append(r)
    out = []
    latest, previous = order[-1], order[-2]
    for provider in {p for p, _ in by}:
        now, before = by.get((provider, latest), []), by.get((provider, previous), [])
        if len(now) < min_n or len(before) < min_n:
            continue
        judged.add(("latency_regression", provider))
        ratio = seconds_per_kb(now) / seconds_per_kb(before)
        if ratio >= 1.3:
            out.append(_signal("latency_regression", provider, ratio, 1.3, len(now), len(now),
                               (ratio - 1), f"time per prompt KB vs build {previous[:8]}",
                               [r["request_id"] for r in now]))
    return out


# ----------------------------------------------------------------- evaluate


def summary_table(rows):
    rows = chat_rows(rows)
    lines = ["| build | requests | answered | Meta AI / ChatGPT turns | median s | failover | nudged |",
             "|---|---:|---:|---|---:|---:|---:|"]
    builds = []
    for r in sorted(rows, key=lambda r: r["t"] or 0):
        if r["build"] not in builds:
            builds.append(r["build"])
    for build in builds:
        group = [r for r in rows if r["build"] == build]
        answered = sum(1 for r in group if r.get("answered"))
        meta = sum(1 for r in group if r["provider"] == "metaai")
        gpt = sum(1 for r in group if r["provider"] == "chatgpt")
        med = _median([r["duration_ms"] / 1000 for r in group if r.get("duration_ms")])
        moved = sum(1 for r in group if len(r["attempts"]) > 1)
        nudged = sum(1 for r in group if r["nudged"])
        lines.append(f"| `{safe(build)[:8]}` | {len(group)} | {answered / len(group):.0%} | "
                     f"{meta} / {gpt} | {med or 0:.1f} | {moved / len(group):.0%} | {nudged} |")
    return "\n".join(lines)


def signal_title(signal):
    return f"[auto-improvement] {safe(signal['detector'])}: {safe(signal['key'])}"


def marker(fingerprint):
    return f"signal:{safe(fingerprint)}"


def signal_body(signal, window):
    samples = ", ".join(f"`{safe(s)}`" for s in signal["samples"])
    return "\n".join([
        "Detected automatically from real traffic by `scripts/evolve.py` (content-free numbers only).",
        "",
        f"- Detector: `{safe(signal['detector'])}`, key `{safe(signal['key'])}`",
        f"- Value: **{signal['value']}** ({signal['unit']}); threshold {signal['threshold']}",
        f"- Requests judged: {signal['n']}; affected: {signal['affected']}; impact score {signal['impact']}",
        f"- Window: {window}",
        f"- Sample request ids (owner-private evidence): {samples or '-'}",
        "",
        "Closes automatically once the detector judges enough traffic on a newer build without firing.",
        "",
        f"<!-- {marker(signal['fingerprint'])} -->",
    ])


def _utc(ms):
    return datetime.fromtimestamp(ms / 1000, tz=timezone.utc).strftime("%Y-%m-%d %H:%M UTC")


def stale_findings(open_issues, findings, rows, now_ms, quiet_days, min_traffic):
    """Open failure issues whose finding has not recurred for quiet_days while
    at least min_traffic requests were served since it was last seen."""
    last_seen = {f["fingerprint"]: f.get("last_seen_ms") or 0 for f in findings}
    out = []
    for issue in open_issues:
        found = re.search(r"finding:([0-9a-f]{16})", issue.get("body") or "")
        if not found:
            continue
        seen = last_seen.get(found.group(1))
        if seen is None or now_ms - seen < quiet_days * 86_400_000:
            continue
        traffic = sum(1 for r in chat_rows(rows) if (r["t"] or 0) > seen)
        if traffic >= min_traffic:
            out.append((issue["number"], seen, traffic))
    return out


# ------------------------------------------------------------- side effects


class Store:
    def __init__(self, directory):
        self.dir = directory
        os.makedirs(directory, mode=0o700, exist_ok=True)
        self.rows_path = os.path.join(directory, "rows.jsonl")
        self.state_path = os.path.join(directory, "state.json")

    def state(self):
        try:
            with open(self.state_path) as handle:
                return json.load(handle)
        except (OSError, json.JSONDecodeError):
            return {}

    def save_state(self, state):
        tmp = self.state_path + ".tmp"
        with open(os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w") as handle:
            json.dump(state, handle, indent=1, sort_keys=True)
        os.replace(tmp, self.state_path)

    def rows(self):
        out = {}
        try:
            with open(self.rows_path) as handle:
                for line in handle:
                    row = json.loads(line)
                    out[row["request_id"]] = row
        except OSError:
            pass
        return sorted(out.values(), key=lambda r: r["t"] or 0)

    def append(self, rows):
        with open(os.open(self.rows_path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600), "a") as handle:
            for row in rows:
                handle.write(json.dumps(row, sort_keys=True) + "\n")


class Gateway:
    def __init__(self, base_url, api_key):
        self.base_url, self.api_key = base_url.rstrip("/"), api_key

    def get(self, path):
        request = urllib.request.Request(self.base_url + path)
        if self.api_key:
            request.add_header("Authorization", f"Bearer {self.api_key}")
        with urllib.request.urlopen(request, timeout=60) as response:
            return json.loads(response.read().decode())

    def requests_since(self, since_ms):
        offset, out = 0, []
        while True:
            query = urllib.parse.urlencode({"since_ms": since_ms, "limit": 1000, "offset": offset})
            page = self.get(f"/v1/audit/requests?{query}")["requests"]
            out += page
            if len(page) < 1000:
                return out
            offset += len(page)


def merges_on_main(days=30):
    """Merge commits on main with their commit time: each was deployed right
    after it merged, so this dates builds that ran before the loop started."""
    try:
        out = subprocess.run(
            ["git", "log", "--first-parent", "origin/main", f"--since={days}.days", "--format=%H %ct"],
            check=True, capture_output=True, text=True,
            cwd=os.path.dirname(os.path.abspath(__file__))).stdout
    except (OSError, subprocess.CalledProcessError):
        return {}
    return {sha: int(ts) * 1000 for sha, ts in (line.split() for line in out.splitlines())}


def collect(gateway, store, state, now_ms):
    health = gateway.get("/health").get("build") or {}
    builds = state.setdefault("builds", {})
    for sha, merged in merges_on_main().items():
        builds.setdefault(sha, merged)
    sha = health.get("source_sha")
    if sha and sha not in builds:
        stamp = health.get("build_timestamp_utc")
        deployed = now_ms
        # A build outside Docker has no timestamp and says "unknown".
        if stamp and stamp != "unknown":
            deployed = int(datetime.strptime(stamp, "%Y-%m-%dT%H:%M:%SZ")
                           .replace(tzinfo=timezone.utc).timestamp() * 1000)
        builds[sha] = deployed
    known = {r["request_id"] for r in store.rows()}
    cursor = state.get("cursor_ms", now_ms - 7 * 86_400_000)
    fresh, pending = [], []
    for summary in gateway.requests_since(cursor):
        if summary.get("path") != CHAT_PATH or summary["request_id"] in known:
            continue
        if summary.get("status") == "in_flight":
            pending.append(summary["started_at_ms"])
            continue
        spans = gateway.get(f"/v1/audit/requests/{summary['request_id']}")["spans"]
        fresh.append(row_from(summary, spans, builds))
    store.append(fresh)
    newest = max([r["t"] for r in fresh] + [cursor])
    # Come back for requests still running; never move past them.
    state["cursor_ms"] = min(pending + [newest]) if pending else newest
    return fresh


def select_judged_rows(window, current, min_n, task_run=False):
    """Choose rows to judge and whether filing is allowed.

    Returns (judged_rows, may_file). Reporting always uses the whole
    window when the running build has too few rows or this is a single
    task run; filing only ever uses the running build's own rows.
    """
    if task_run or len(chat_rows(current)) < 4 * min_n:
        return window, False
    return current, True


def gh(*args):
    return subprocess.run(["gh", *args], check=True, capture_output=True, text=True).stdout


def open_issues(label):
    return json.loads(gh("issue", "list", "--label", label, "--state", "open", "--limit", "200",
                         "--json", "number,body"))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--gateway", default="http://127.0.0.1:8080")
    parser.add_argument("--api-key-env", default="CHAT_GATEWAY_API_KEY")
    parser.add_argument("--store", default=os.path.expanduser("~/.chat-gateway-evolve"))
    parser.add_argument("--since-ms", type=int, help="report only on requests from this time (one task run)")
    parser.add_argument("--until-ms", type=int)
    parser.add_argument("--window-hours", type=float, default=72.0)
    parser.add_argument("--min-n", type=int, default=5)
    parser.add_argument("--quiet-days", type=float, default=7.0)
    parser.add_argument("--min-traffic", type=int, default=100)
    parser.add_argument("--max-issues", type=int, default=3)
    parser.add_argument("--file", action="store_true", help="file, comment and close on GitHub")
    args = parser.parse_args(argv)

    now_ms = int(time.time() * 1000)
    store, gateway = Store(args.store), Gateway(args.gateway, os.environ.get(args.api_key_env))
    state = store.state()
    fresh = collect(gateway, store, state, now_ms)
    store.save_state(state)
    rows = store.rows()
    since = args.since_ms or now_ms - int(args.window_hours * 3_600_000)
    window = [r for r in rows if (r["t"] or 0) >= since and (args.until_ms is None or r["t"] <= args.until_ms)]
    latest = build_at(state.get("builds", {}), now_ms)
    current = [r for r in window if r["build"] == latest]
    # Judge the build that is running now; fall back to the whole window
    # (a task run, or too little traffic yet) and say which one was used.
    judged_rows, may_file = select_judged_rows(window, current, args.min_n,
                                               task_run=bool(args.since_ms))
    signals, judged = detect(judged_rows, args.min_n)
    scope = "all requests in the window" if judged_rows is window else f"build `{safe(latest)[:8]}` only"
    span = f"{_utc(since)} to {_utc(args.until_ms or now_ms)}"

    print(f"# Gateway evolution report\n\nCollected {len(fresh)} new requests; "
          f"{len(window)} in the window {span}.\n\n{summary_table(window)}\n")
    print(f"## Signals, most impact first ({scope})\n")
    for s in signals:
        print(f"- `{s['detector']}` `{s['key']}`: {s['value']} ({s['unit']}, threshold {s['threshold']}); "
              f"{s['affected']} of {s['n']} affected; impact {s['impact']}")
    if not signals:
        print("- none")
    if args.file and not may_file:
        print("\nNothing is filed until the running build has enough traffic: "
              f"{len(chat_rows(current))} current-build requests, need {4 * args.min_n}.")

    if not args.since_ms:
        # Hermes' half: try, keep or remove guidance. A dry run only shows it.
        lines = hermes_evolve.tick(rows, now_ms, args.store, apply=args.file)
        if lines is not None:
            print("\n## Hermes' own guidance\n\n" + "\n".join(lines))

    if args.since_ms or not args.file:
        return 0
    reported = state.setdefault("signals", {})
    issues = {}
    for issue in open_issues(LABEL):
        found = re.search(r"signal:([0-9a-f]{16})", issue.get("body") or "")
        if found:
            issues[found.group(1)] = issue["number"]
    for s in signals[: args.max_issues] if may_file else []:
        last = reported.get(s["fingerprint"], {})
        if s["fingerprint"] in issues:
            if now_ms - last.get("reported_ms", 0) >= 86_400_000:
                gh("issue", "comment", str(issues[s["fingerprint"]]), "--body", signal_body(s, span))
                reported[s["fingerprint"]] = {"reported_ms": now_ms}
            continue
        subprocess.run(["gh", "label", "create", LABEL, "--color", "0E8A16", "--description",
                        "Filed by scripts/evolve.py from real-traffic quality signals"], capture_output=True)
        url = gh("issue", "create", "--title", signal_title(s), "--body", signal_body(s, span),
                 "--label", LABEL).strip()
        issues[s["fingerprint"]] = int(url.rsplit("/", 1)[-1])
        reported[s["fingerprint"]] = {"reported_ms": now_ms, "detector": s["detector"], "key": s["key"]}
        print(f"filed #{issues[s['fingerprint']]}", file=sys.stderr)

    # Verify: close what the current build no longer shows.
    firing = {s["fingerprint"] for s in signals}
    _, judged_now = detect(current, args.min_n)
    for fingerprint, number in issues.items():
        meta = reported.get(fingerprint, {})
        key = (meta.get("detector"), meta.get("key"))
        if fingerprint not in firing and key in judged_now:
            gh("issue", "close", str(number), "--comment",
               f"Not firing on build `{safe(latest)[:8]}` across {len(chat_rows(current))} real requests "
               f"(`scripts/evolve.py`). Reopened as a new issue if it comes back.")
            print(f"closed #{number}", file=sys.stderr)
    findings = gateway.get("/v1/audit/findings?since_ms=0&limit=1000")["findings"]
    for number, seen, traffic in stale_findings(open_issues(FAILURE_LABEL), findings, rows, now_ms,
                                                 args.quiet_days, args.min_traffic):
        gh("issue", "close", str(number), "--comment",
           f"Not seen since {_utc(seen)} across {traffic} real requests (`scripts/evolve.py`). "
           "`audit_triage.py` files a new issue that names this one if it recurs.")
        print(f"closed #{number}", file=sys.stderr)
    store.save_state(state)
    return 0


if __name__ == "__main__":
    sys.exit(main())
