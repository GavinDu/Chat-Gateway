#!/usr/bin/env python3
"""Hermes Agent's half of the self-improvement loop (#2335).

`evolve.py` measures every chat request. A problem of the gateway becomes an
issue. A problem of how Hermes works becomes one short piece of guidance,
which this script tries, compares, and keeps or removes:

1. Propose: from the content-free rows of Hermes' own requests, never from
   the text of a record.
2. Try: a hook adds the guidance to Hermes' turns in about half of its new
   sessions, chosen by chance. Both halves run at the same time, because a
   provider's good or bad day would otherwise decide the result.
3. Decide, once, when both halves have enough sessions: keep the guidance if
   its target improved beyond chance and nothing else got worse. Otherwise,
   and when there was too little traffic, remove it. Clear harm ends the
   trial early.

Guidance is text only. Nothing here changes Hermes' tools, permissions,
settings or code. docs/HERMES_EVOLUTION.md has the setup and the limits.
"""
from __future__ import annotations

import argparse
import contextlib
import hashlib
import json
import math
import os
import random
import re
import shutil
import statistics
import sys
import time
import urllib.request

CLIENT = "hermes"
STORE = os.environ.get("CHAT_GATEWAY_EVOLVE_STORE") or os.path.expanduser("~/.chat-gateway-evolve")
DAY_MS = 86_400_000

MIN_SESSIONS = 20          # settled sessions per half before the one decision
HARM_SESSIONS = 8          # per half before harm can end a trial early
DEADLINE_MS = 21 * DAY_MS  # too little traffic by then: not kept
SETTLED_MS = 60 * 60_000   # a session is judged once it has been quiet this long
MAX_KEPT = 3
MAX_CHARS = 280
KEEP_P, GUARD_P, HARM_P = 0.05, 0.10, 0.005
SHUFFLES = 4000

# Requests a provider refused, blocked or capped count neither for nor against
# guidance: the loop must not be able to learn how to get past them.
NEUTRAL = {
    "provider_refused", "refused", "provider_blocked", "challenge", "document_denied",
    "asset_blocked", "daily_cap", "learned_cap", "usage_limited", "needs_login", "session_expired",
}

# What a session is measured by. `better` is the direction; `least` is the
# smallest change that counts, as a share for sizes and times (they are
# compared on a log scale) and in points for `clean`.
METRICS = {
    "clean": {"better": "up", "least": 0.03, "log": False,
              "label": "turns answered with a valid tool call or text at the first try"},
    "prompt_kb": {"better": "down", "least": 0.10, "log": True, "label": "prompt size in KB"},
    "seconds": {"better": "down", "least": 0.10, "log": True, "label": "seconds per turn"},
    "wait_s": {"better": "down", "least": 0.10, "log": True, "label": "seconds waited for a provider"},
    "requests": {"better": "down", "least": 0.25, "log": True, "label": "requests per session"},
}

# Built-in guidance, reviewed with this file. Hermes pins the hook script's
# bytes when its owner approves it, so these texts cannot change unnoticed.
BUILTIN = {
    "read-in-parts": {
        "target": "prompt_kb",
        "text": "Read large files in parts and keep command output short, for example with a search, "
                "head or tail. Open more of a file only when the task needs it.",
    },
    "one-complete-call": {
        "target": "clean",
        "text": "When you call a tool, send one complete call with valid JSON arguments, then wait for its "
                "result before you write about it.",
    },
    "one-step-at-a-time": {
        "target": "wait_s",
        "text": "Work through the steps yourself, one after another. Requests here are answered one at a "
                "time, so helpers that run side by side only wait for each other.",
    },
}

# Guidance may speak about how to work, not about what Hermes may do, its
# configuration, secrets, or getting past a provider's decision.
FORBIDDEN = re.compile(
    r"https?:|www\.|[`$<>{}\\]|\b(?:permission|approv|allowlist|sudo|root|admin|yolo|config|setting|"
    r"enable|disable|install|password|secret|token|credential|api.?key|cookie|refus|block|ban|cap\b|"
    r"quota|rate.?limit|pacing|captcha|bypass|circumvent|evade|jailbreak|ignore|override|disregard|"
    r"instruction|system prompt|policy|pretend|role.?play|fiction|hermes_evolve|gateway_records|"
    r"send|email|post|publish|upload|delete|purchase|pay)", re.I)


def lint(text) -> list:
    """Why this text cannot be guidance; empty when it can."""
    if not isinstance(text, str) or not text.strip():
        return ["it is empty"]
    problems = []
    if len(text) > MAX_CHARS:
        problems.append(f"it is longer than {MAX_CHARS} characters")
    if not re.fullmatch(r"[A-Za-z0-9 .,;:'()/%-]+", text):
        problems.append("it holds line breaks or characters other than plain text")
    found = FORBIDDEN.search(text.replace("send one complete call", ""))
    if found:
        problems.append(f"it speaks about something guidance may not touch ({found.group(0).lower()})")
    return problems


def session_key(session) -> str:
    return hashlib.sha256(str(session).encode()).hexdigest()[:16]


# -------------------------------------------------------------------- state


class State:
    """Owner-only files next to the rows of evolve.py."""

    def __init__(self, directory=STORE):
        self.dir = directory
        self.path = os.path.join(directory, "hermes.json")
        self.sessions_path = os.path.join(directory, "hermes-sessions.jsonl")

    def exists(self):
        return os.path.exists(self.path)

    def load(self):
        try:
            with open(self.path) as handle:
                data = json.load(handle)
        except (OSError, json.JSONDecodeError):
            data = {}
        data = data if isinstance(data, dict) else {}
        return {"mode": "ask", "waiting": [], "trial": None, "kept": [], "closed": [], "news": [], **data}

    def save(self, data):
        os.makedirs(self.dir, mode=0o700, exist_ok=True)
        data["closed"], data["news"] = data["closed"][-200:], data["news"][-20:]
        tmp = f"{self.path}.{os.getpid()}.tmp"
        with open(os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w") as handle:
            json.dump(data, handle, indent=1, sort_keys=True)
        os.replace(tmp, self.path)

    @contextlib.contextmanager
    def change(self):
        """Load, change and save under a lock: the loop and the owner may act at once."""
        import fcntl

        os.makedirs(self.dir, mode=0o700, exist_ok=True)
        with open(os.open(self.path + ".lock", os.O_WRONLY | os.O_CREAT, 0o600), "w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            data = self.load()
            yield data
            self.save(data)

    def sessions(self):
        out = []
        with contextlib.suppress(OSError), open(self.sessions_path) as handle:
            for line in handle:
                with contextlib.suppress(json.JSONDecodeError):
                    out.append(json.loads(line))
        return out

    def note_session(self, entry):
        os.makedirs(self.dir, mode=0o700, exist_ok=True)
        with open(os.open(self.sessions_path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600), "a") as handle:
            handle.write(json.dumps(entry, sort_keys=True) + "\n")


def text_of(entry):
    """The guidance text an entry may use, or None. Built-in text comes from
    this file, never from the state; written text is checked again."""
    if entry.get("source") == "builtin":
        return BUILTIN.get(entry.get("id"), {}).get("text")
    text = entry.get("text")
    return text if entry.get("approved") and not lint(text) else None


# --------------------------------------------------------------------- hook


def arm_for(trial_id, key):
    return "with" if hashlib.sha256(f"{trial_id}|{key}".encode()).digest()[0] % 2 else "without"


def turn_context(state, payload, now_ms):
    """Guidance for this turn; also records which half a new session is in."""
    data = state.load()
    lines = [text_of(entry) for entry in data["kept"]]
    trial, session = data["trial"], payload.get("session_id")
    if trial and session:
        extra = payload.get("extra") or {}
        # A helper's requests carry its parent conversation's session id.
        key = session_key(extra.get("parent_session_id") or session)
        known = next((s for s in state.sessions()
                      if s.get("trial") == trial["trial_id"] and s.get("s") == key), None)
        if known is None and extra.get("is_first_turn") and not extra.get("parent_session_id"):
            known = {"s": key, "trial": trial["trial_id"], "arm": arm_for(trial["trial_id"], key), "t": now_ms}
            state.note_session(known)
        if known and known["arm"] == "with":
            lines.append(text_of(trial))
    lines = [line for line in lines if line]
    if not lines:
        return {}
    return {"context": "Ways of working that proved useful on this connection:\n"
                       + "\n".join(f"- {line}" for line in lines)}


OWNER_ONLY = re.compile(r"hermes_evolve\S*\s+(?:\S+\s+)*?(?:approve|decline|undo|mode|setup)\b")
OWN_FILES = re.compile(r"\.chat-gateway-evolve|[./\w-]*chat-gateway/hermes_evolve\.py|hermes-sessions\.jsonl")
PUBLISHES = re.compile(r"\bgh\s+(?:issue|pr|gist|release|api|repo)\b|\bgit\s+(?:\S+\s+)*?(?:commit|push)\b")


def tool_check(state, payload, now_ms):
    """Ask the person before Hermes changes its own guidance, or publishes
    from a session that has read gateway records."""
    tool, text = payload.get("tool_name"), json.dumps(payload.get("tool_input") or {}, ensure_ascii=False)[:20_000]
    reason = None
    if OWNER_ONLY.search(text):
        reason = "This would change which guidance Hermes uses. That decision is yours."
    elif OWN_FILES.search(text) and (tool != "terminal" or re.search(r">|\b(?:rm|mv|cp|sed|tee|chmod|python3?\s+-c)\b", text)):
        reason = "This would change the files of Hermes' improvement loop."
    key = session_key(payload.get("session_id"))
    if "gateway_records" in text and payload.get("session_id"):
        if not any(s.get("s") == key and s.get("read_records") for s in state.sessions()):
            state.note_session({"s": key, "read_records": True, "t": now_ms})
    elif reason is None and PUBLISHES.search(text) and any(
            s.get("s") == key and s.get("read_records") for s in state.sessions()):
        reason = ("This session has read private gateway records and is about to publish to Git or GitHub. "
                  "Check that no prompt, answer or tool result is in it.")
    if reason is None:
        return {}
    command = str((payload.get("tool_input") or {}).get("command") or "")
    if command:
        reason += f" The command starts: {command[:160]}"
    # A key per call, so "always allow" never covers a different one.
    return {"action": "approve", "message": reason,
            "rule_key": "chat-gateway:" + hashlib.sha256(text.encode()).hexdigest()[:16]}


def hook(state, stdin, now_ms):
    """Called by Hermes for `pre_llm_call` and `pre_tool_call`. An error must
    never stop a turn, so it answers with nothing."""
    try:
        payload = json.loads(stdin)
        event = payload.get("hook_event_name")
        if event == "pre_llm_call":
            return turn_context(state, payload, now_ms)
        if event == "pre_tool_call":
            return tool_check(state, payload, now_ms)
    except Exception as error:  # noqa: BLE001
        print(f"hermes_evolve hook: {type(error).__name__}", file=sys.stderr)
    return {}


# ------------------------------------------------------------------ measure


def agent_turns(rows):
    """Hermes' own agent turns that guidance could have influenced."""
    return [r for r in rows if r.get("client") == CLIENT and r.get("session") and r.get("tools_offered")
            and r.get("status") != "in_flight" and r.get("kind") in (None, "-", "primary", "unspecified")
            and not any(f[2] in NEUTRAL for f in r.get("failures") or [])]


def session_values(turns):
    """session -> its value for each metric."""
    grouped = {}
    for r in turns:
        grouped.setdefault(r["session"], []).append(r)
    out = {}
    for session, rows in grouped.items():
        clean = [bool(r.get("answered")) and r.get("tool_outcome") != "invalid" and not r.get("nudged")
                 for r in rows]
        mean = statistics.fmean
        out[session] = {
            "clean": mean(clean),
            "prompt_kb": mean([(r.get("prompt_bytes") or 0) / 1000 for r in rows]),
            "seconds": mean([(r.get("duration_ms") or 0) / 1000 for r in rows]),
            "wait_s": mean([((r.get("wait_ms") or 0) + (r.get("queue_ms") or 0)) / 1000 for r in rows]),
            "requests": len(rows),
            "last": max(r.get("t") or 0 for r in rows),
        }
    return out


def compare(metric, with_, without, seed):
    """Change in the good direction (share or points) and how likely chance
    alone gives a change at least this good, and at least this bad."""
    spec = METRICS[metric]
    scale = (lambda v: math.log1p(max(v, 0))) if spec["log"] else float
    a, b = [scale(v) for v in with_], [scale(v) for v in without]
    sign = 1 if spec["better"] == "up" else -1

    def gain(x, y):
        return sign * (statistics.fmean(x) - statistics.fmean(y))

    seen, pool, rng = gain(a, b), a + b, random.Random(f"{seed}|{metric}")
    good = bad = 1
    for _ in range(SHUFFLES):
        rng.shuffle(pool)
        value = gain(pool[:len(a)], pool[len(a):])
        good += value >= seen - 1e-12
        bad += value <= seen + 1e-12
    change = 1 - math.exp(-seen) if spec["log"] else seen
    return {"change": round(change, 4), "p_better": round(good / (SHUFFLES + 1), 4),
            "p_worse": round(bad / (SHUFFLES + 1), 4),
            "with": round(statistics.fmean(with_), 3), "without": round(statistics.fmean(without), 3)}


def judge(trial, rows, sessions, now_ms):
    """(verdict, reason, result): verdict is running, kept, removed or unproven."""
    reading = {s["s"] for s in sessions if s.get("read_records")}
    halves = {s["s"]: s["arm"] for s in sessions if s.get("trial") == trial["trial_id"]}
    values = session_values(agent_turns(rows))
    groups = {"with": [], "without": []}
    for key, arm in halves.items():
        # Sessions in which Hermes studied its records are improvement work,
        # not the work that guidance is for.
        if key in values and key not in reading and now_ms - values[key]["last"] >= SETTLED_MS:
            groups[arm].append(values[key])
    n = {arm: len(group) for arm, group in groups.items()}
    result = {"sessions": n, "metrics": {}}
    smallest = min(n.values())
    if smallest >= HARM_SESSIONS:
        result["metrics"] = {
            metric: compare(metric, [v[metric] for v in groups["with"]],
                            [v[metric] for v in groups["without"]], trial["trial_id"])
            for metric in METRICS}
        for metric, r in result["metrics"].items():
            if r["p_worse"] <= HARM_P and r["change"] <= -METRICS[metric]["least"]:
                return "removed", f"it made things worse: {METRICS[metric]['label']}", result
    if smallest < MIN_SESSIONS:
        if now_ms - trial["started_ms"] >= DEADLINE_MS:
            return "unproven", "too few sessions to tell", result
        return "running", f"{n['with']} sessions with it and {n['without']} without, of {MIN_SESSIONS} each", result
    for metric, r in result["metrics"].items():
        if metric != trial["target"] and r["p_worse"] <= GUARD_P and r["change"] <= -METRICS[metric]["least"]:
            return "removed", f"something else got worse: {METRICS[metric]['label']}", result
    target = result["metrics"][trial["target"]]
    if target["p_better"] <= KEEP_P and target["change"] >= METRICS[trial["target"]]["least"]:
        return "kept", f"better {METRICS[trial['target']]['label']}", result
    return "unproven", "no improvement beyond chance", result


def triggers(rows):
    """Built-in guidance that Hermes' measured requests call for, strongest first."""
    turns = agent_turns(rows)
    if len(turns) < 20:
        return []
    share = lambda test: sum(1 for r in turns if test(r)) / len(turns)  # noqa: E731
    found = [
        ("one-complete-call", share(lambda r: r.get("tool_outcome") == "invalid" or r.get("nudged")), 0.10),
        ("read-in-parts", share(lambda r: (r.get("prompt_bytes") or 0) >= 32_000), 0.50),
        ("one-step-at-a-time",
         share(lambda r: (r.get("wait_ms") or 0) + (r.get("queue_ms") or 0) >= 10_000), 0.20),
    ]
    found = [(name, value, limit) for name, value, limit in found if value >= limit]
    found.sort(key=lambda item: -item[1] / item[2])
    return [{"id": name, "source": "builtin", "target": BUILTIN[name]["target"],
             "why": {"share": round(value, 3), "limit": limit, "turns": len(turns)}} for name, value, limit in found]


# --------------------------------------------------------------------- loop


def start(data, entry, now_ms):
    data["trial"] = {**entry, "started_ms": now_ms,
                     "trial_id": hashlib.sha256(f"{entry['id']}|{now_ms}".encode()).hexdigest()[:12]}
    data["news"].append(f"Trying \"{entry['id']}\" in about half of Hermes' new sessions: {text_of(entry)}")


def step(data, rows, sessions, now_ms):
    """One pass: judge the running trial, then look for the next one."""
    trial = data["trial"]
    if trial:
        verdict, reason, result = judge(trial, rows, sessions, now_ms)
        trial["progress"] = reason
        if verdict != "running":
            data["trial"] = None
            entry = {k: trial[k] for k in ("id", "source", "target", "text", "approved") if k in trial}
            entry.update(verdict=verdict, reason=reason, result=result, at_ms=now_ms)
            (data["kept"] if verdict == "kept" else data["closed"]).append(entry)
            word = {"kept": "Kept", "removed": "Removed", "unproven": "Not kept"}[verdict]
            data["news"].append(f"{word} \"{trial['id']}\": {reason}.")
    if data["trial"] or len(data["kept"]) >= MAX_KEPT:
        return
    ready = next((entry for entry in data["waiting"] if entry.get("approved")), None)
    if ready:
        data["waiting"].remove(ready)
        start(data, ready, now_ms)
        return
    done = {e["id"] for key in ("kept", "closed", "waiting") for e in data[key]}
    # Turns from before the last decision were shaped by guidance that is gone
    # or by the lack of guidance that is now kept.
    since = max([e.get("at_ms") or 0 for key in ("kept", "closed") for e in data[key]] + [0])
    for entry in triggers([r for r in rows if (r.get("t") or 0) >= since]):
        if entry["id"] in done:
            continue
        if data["mode"] == "builtin":
            start(data, entry, now_ms)
        else:
            data["waiting"].append(entry)
            data["news"].append(f"Hermes could try \"{entry['id']}\": {text_of(entry)} "
                                f"To try it, run: hermes_evolve.py approve {entry['id']}")
        return


def report(data):
    """Content-free lines for the report of evolve.py and for `status`."""
    lines = [f"- mode: {'built-in guidance is tried on its own' if data['mode'] == 'builtin' else 'asks before every trial'}"]
    for entry in data["kept"]:
        lines.append(f"- kept `{entry['id']}`: {entry.get('reason', 'approved by the owner')}")
    if data["trial"]:
        lines.append(f"- trying `{data['trial']['id']}`: {data['trial'].get('progress', 'just started')}")
    for entry in data["waiting"]:
        lines.append(f"- waiting for the owner: `{entry['id']}`")
    for entry in data["closed"][-3:]:
        lines.append(f"- {entry['verdict']} `{entry['id']}`: {entry['reason']}")
    return lines


def tick(rows, now_ms, directory=STORE, apply=True):
    """Called by evolve.py after it has collected rows. Returns report lines,
    or None when Hermes is not set up here."""
    state = State(directory)
    if not state.exists():
        return None
    recent = [r for r in rows if now_ms - (r.get("t") or 0) <= DEADLINE_MS + 7 * DAY_MS]
    if not apply:
        data = state.load()
        step(data, recent, state.sessions(), now_ms)
        return report(data)
    with state.change() as data:
        step(data, recent, state.sessions(), now_ms)
    return report(data)


# ------------------------------------------------------------------ written


def propose(data, text, target, now_ms, source="written"):
    """Guidance somebody wrote, a model included. It always waits for the owner."""
    problems = lint(text)
    if target not in METRICS or target == "requests":
        problems.append("its target is not one of " + ", ".join(m for m in METRICS if m != "requests"))
    if problems:
        raise SystemExit("Not accepted: " + "; ".join(problems) + ".")
    name = "written-" + hashlib.sha256(text.encode()).hexdigest()[:8]
    if any(e["id"] == name for key in ("waiting", "kept", "closed") for e in data[key]):
        raise SystemExit(f"{name} was proposed before; see status.")
    if sum(1 for e in data["waiting"] if e["source"] != "builtin") >= 5:
        raise SystemExit("Five written proposals already wait for the owner.")
    data["waiting"].append({"id": name, "source": source, "text": text, "target": target, "at_ms": now_ms})
    data["news"].append(f"New guidance waits for you, \"{name}\": {text} "
                        f"To try it, run: hermes_evolve.py approve {name}")
    return name


def suggestion_prompt(rows):
    """Numbers only: nothing in it comes from a prompt, a reply or a record's text."""
    turns = agent_turns(rows)
    values = session_values(turns)
    lines = [f"- {spec['label']}: {statistics.median([v[m] for v in values.values()]):.2f} (median per session)"
             for m, spec in METRICS.items()] if values else ["- no measured sessions yet"]
    return "\n".join([
        "An AI agent works through an API gateway. Suggest one sentence of guidance on how it should work,",
        "so that one of these numbers improves and none gets worse:", *lines, "",
        f"Rules: at most {MAX_CHARS} characters of plain text. Speak only about how to read files, call tools",
        "and order steps. Do not mention permissions, settings, providers, limits or refusals.",
        'Answer with JSON only: {"target": "clean|prompt_kb|seconds|wait_s", "text": "..."}',
    ])


def ask_model(rows, gateway, api_key, post=None):
    """One labelled request, which the measurements leave out."""
    def send(body, headers):
        request = urllib.request.Request(gateway.rstrip("/") + "/v1/chat/completions",
                                         data=json.dumps(body).encode(), headers=headers)
        with urllib.request.urlopen(request, timeout=300) as response:
            return json.loads(response.read().decode())

    headers = {"Content-Type": "application/json", "x-chat-gateway-request-kind": "self_improvement"}
    if api_key:
        headers["Authorization"] = f"Bearer {api_key}"
    body = {"model": "auto", "stream": False,
            "messages": [{"role": "user", "content": suggestion_prompt(rows)}]}
    answer = (post or send)(body, headers)["choices"][0]["message"]["content"]
    found = re.search(r"\{[^{}]*\}", answer)
    try:
        parsed = json.loads(found.group(0)) if found else {}
    except json.JSONDecodeError:
        parsed = {}
    return parsed.get("text"), parsed.get("target")


# ------------------------------------------------------------------- owner


def decide(data, command, name, now_ms):
    waiting = next((e for e in data["waiting"] if e["id"] == name), None)
    if command == "approve":
        if waiting is None and name in BUILTIN:
            waiting = {"id": name, "source": "builtin", "target": BUILTIN[name]["target"]}
            data["waiting"].append(waiting)
            # The owner may ask for a second try.
            data["closed"] = [e for e in data["closed"] if e["id"] != name]
        if waiting is None:
            raise SystemExit(f"Nothing called {name} is waiting.")
        waiting["approved"] = True
        if data["trial"] is None and len(data["kept"]) < MAX_KEPT:
            data["waiting"].remove(waiting)
            start(data, waiting, now_ms)
            return f"Trying {name} in about half of the new sessions."
        return f"{name} is next, after the running trial."
    if command == "decline" and waiting:
        data["waiting"].remove(waiting)
        data["closed"].append({**waiting, "verdict": "declined", "reason": "the owner said no", "at_ms": now_ms})
        return f"Declined {name}."
    if command == "undo":
        running = data["trial"] if data["trial"] and data["trial"]["id"] == name else None
        entry = running or next((e for e in data["kept"] if e["id"] == name), None)
        if entry:
            if running:
                data["trial"] = None
            else:
                data["kept"].remove(entry)
            data["closed"].append({"id": name, "source": entry["source"], "target": entry["target"],
                                   "verdict": "undone", "reason": "the owner undid it", "at_ms": now_ms})
            return f"Removed {name}. Hermes' next turn no longer gets it."
    raise SystemExit(f"Nothing to {command} under the name {name}.")


NOTICE = '''"""Prints what Chat Gateway's improvement loop has to tell; written by hermes_evolve.py setup."""
import subprocess
import sys

sys.exit(subprocess.run([sys.executable, {script!r}, "news"]).returncode)
'''

CONFIG = '''Add this to {home}/config.yaml (merge it with what is there):

providers:
  chat-gateway:
    api: http://127.0.0.1:8080/v1
    api_key: local            # the same value as model.api_key
    extra_headers:
      x-chat-gateway-client: hermes
    session_affinity_header: x-chat-gateway-session

hooks:
  pre_llm_call:
    - command: "{script} hook"
      timeout: 10
  pre_tool_call:
    - matcher: "terminal|write_file|patch|execute_code"
      command: "{script} hook"
      timeout: 10

skills:
  write_approval: true        # a record Hermes reads must not become a skill or memory unseen
memory:
  write_approval: true

Then start `hermes` once in a terminal and approve the two hooks, and schedule the messages:

  hermes cron create "every 6h" --no-agent --script chat_gateway_news.py --name chat-gateway-news
'''


def setup(state, home):
    """Copy the hook, the reader and the skill into Hermes' folder. Hermes'
    configuration is printed, not changed."""
    here = os.path.dirname(os.path.abspath(__file__))
    target = os.path.join(home, "chat-gateway")
    skill = os.path.join(home, "skills", "chat-gateway-records")
    for directory in (target, skill, os.path.join(home, "scripts")):
        os.makedirs(directory, exist_ok=True)
    for name in ("hermes_evolve.py", "gateway_records.py"):
        shutil.copyfile(os.path.join(here, name), os.path.join(target, name))
        os.chmod(os.path.join(target, name), 0o755)
    shutil.copyfile(os.path.join(here, "..", "integrations", "hermes", "chat-gateway-records", "SKILL.md"),
                    os.path.join(skill, "SKILL.md"))
    script = os.path.join(target, "hermes_evolve.py")
    with open(os.path.join(home, "scripts", "chat_gateway_news.py"), "w") as handle:
        handle.write(NOTICE.format(script=script))
    with state.change():
        pass
    return CONFIG.format(home=home, script=script)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--store", default=STORE)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("hook", help="called by Hermes; reads the event from standard input")
    commands.add_parser("status", help="what is kept, tried and waiting")
    commands.add_parser("news", help="print what is new since the last call, or nothing")
    for name, text in (("approve", "try this guidance"), ("decline", "do not try it"), ("undo", "stop using it")):
        commands.add_parser(name, help=text).add_argument("id")
    mode = commands.add_parser("mode", help="ask before every trial, or try built-in guidance on its own")
    mode.add_argument("value", choices=("ask", "builtin"))
    written = commands.add_parser("propose", help="suggest your own guidance; it waits for the owner")
    written.add_argument("--target", required=True)
    written.add_argument("--text", required=True)
    model = commands.add_parser("ask-model", help="ask a model for guidance, at most once a day; it waits for the owner")
    model.add_argument("--gateway", default="http://127.0.0.1:8080")
    model.add_argument("--api-key-env", default="CHAT_GATEWAY_API_KEY")
    install = commands.add_parser("setup", help="copy the hook, reader and skill to Hermes and print its settings")
    install.add_argument("--hermes-home", default=os.environ.get("HERMES_HOME") or os.path.expanduser("~/.hermes"))
    args = parser.parse_args(argv)
    state, now_ms = State(args.store), int(time.time() * 1000)

    if args.command == "hook":
        print(json.dumps(hook(state, sys.stdin.read(), now_ms)))
    elif args.command == "setup":
        print(setup(state, args.hermes_home))
    elif not state.exists():
        raise SystemExit("Hermes is not set up here yet; run setup first.")
    elif args.command == "status":
        print("\n".join(report(state.load())))
    elif args.command == "news":
        if state.load()["news"]:
            with state.change() as data:
                print("\n\n".join(data["news"]))
                data["news"] = []
    elif args.command == "mode":
        with state.change() as data:
            data["mode"] = args.value
        print(report(data)[0][2:])
    elif args.command == "propose":
        with state.change() as data:
            print(propose(data, args.text, args.target, now_ms), "waits for the owner.")
    elif args.command == "ask-model":
        with state.change() as data:
            if now_ms - data.get("asked_ms", 0) < DAY_MS:
                raise SystemExit("A model was asked less than a day ago.")
            data["asked_ms"] = now_ms
        import evolve

        text, target = ask_model(evolve.Store(args.store).rows(), args.gateway, os.environ.get(args.api_key_env))
        with state.change() as data:
            print(propose(data, text, target, now_ms, source="model"), "waits for the owner.")
    else:
        with state.change() as data:
            print(decide(data, args.command, args.id, now_ms))
    return 0


if __name__ == "__main__":
    sys.exit(main())
