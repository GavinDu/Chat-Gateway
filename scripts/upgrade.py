#!/usr/bin/env python3
"""Upgrade Chat Gateway while the running version keeps serving (#2316).

A front door container owns the published loopback port and forwards each
request to one gateway version. An upgrade builds and checks a candidate away
from the running version, starts it beside that version, sends new requests to
it, and watches. Requests already running finish where they started. A
candidate that fails a check never gets a request; one that turns bad after
the switch is replaced by the previous version.

  adopt     Move the single container from docker-run.sh behind a front door.
  build     Build a candidate image from an exact commit with a low priority.
  check     Check an image without touching the running version.
  deploy    Check an image, switch new requests to it, watch, and finish.
  run       build and deploy in one step: the call for a fix or evolve job.
  rollback  Send new requests back to the previous version.
  replace-front-door  Rarely needed: closes the port for a moment.
  status, active, start, stop

Exit codes: 0 done; 2 cannot start (nothing was changed); 3 the candidate was
rejected before it got a request; 4 the candidate was replaced by the previous
version after the switch; 5 stopped by an unexpected error. The last line on
stdout is a JSON result without any request content. See docs/UPGRADES.md.
"""
from __future__ import annotations

import argparse
import contextlib
import fcntl
import json
import os
import pathlib
import re
import subprocess
import sys
import time
import urllib.request

ROOT = pathlib.Path(__file__).resolve().parent.parent
HELPER = ROOT / "scripts" / "docker-run.sh"
BINARY = "/usr/local/bin/chat-gateway-rs"

OWNER = os.environ.get("CHAT_GATEWAY_CONTAINER", "chat-gateway")
EDGE = os.environ.get("CHAT_GATEWAY_EDGE_CONTAINER", f"{OWNER}-edge")
DATA_VOLUME = os.environ.get("CHAT_GATEWAY_DATA_VOLUME", "chat-gateway-data")
CONFIG_VOLUME = os.environ.get("CHAT_GATEWAY_CONFIG_VOLUME", "chat-gateway-config")
PORT = os.environ.get("PORT", "8080")
STATE_DIR = pathlib.Path(
    os.environ.get("CHAT_GATEWAY_UPGRADE_DIR", pathlib.Path.home() / ".chat-gateway-upgrade")
)
BUILDER = os.environ.get("CHAT_GATEWAY_BUILDER", "chat-gateway-candidate")

DONE, CANNOT_START, REJECTED, ROLLED_BACK, UNEXPECTED = 0, 2, 3, 4, 5


class Stop(Exception):
    """Ends the command with an exit code and a reason for the result."""

    def __init__(self, code: int, reason: str, detail: str = ""):
        super().__init__(reason)
        self.code, self.reason, self.detail = code, reason, detail


def say(text: str) -> None:
    print(f"{time.strftime('%H:%M:%S')} {text}", file=sys.stderr, flush=True)


def docker(*args: str, check: bool = True, timeout: float = 120) -> str:
    try:
        done = subprocess.run(
            ["docker", *args], capture_output=True, text=True, timeout=timeout, check=False
        )
    except subprocess.TimeoutExpired as error:
        raise Stop(UNEXPECTED, "docker_timed_out", f"docker {args[0]}") from error
    if check and done.returncode != 0:
        raise Stop(UNEXPECTED, "docker_failed", f"docker {args[0]}: {done.stderr.strip()[-400:]}")
    return done.stdout.strip() if done.returncode == 0 else ""


def config_file() -> str:
    """The owner's config: as set, beside this checkout, or as the running
    version was started (a repair job runs from another checkout)."""
    chosen = os.environ.get("CHAT_GATEWAY_CONFIG")
    if chosen or (ROOT / "config.yaml").is_file():
        return chosen or str(ROOT / "config.yaml")
    for entry in [*versions(), inspect(OWNER)]:
        source = ((entry or {}).get("Config", {}).get("Labels") or {}).get(
            "chat-gateway.config-source"
        )
        if source and pathlib.Path(source).is_file():
            return source
    raise Stop(CANNOT_START, "config_not_found", "set CHAT_GATEWAY_CONFIG")


def helper(*args: str, **env: str) -> None:
    done = subprocess.run(
        ["bash", str(HELPER), *args],
        env={**os.environ, "CHAT_GATEWAY_CONFIG": config_file(), **env},
        capture_output=True,
        text=True,
        timeout=300,
        check=False,
    )
    if done.returncode != 0:
        raise Stop(UNEXPECTED, "start_failed", done.stderr.strip()[-400:])


def inspect(container: str) -> dict | None:
    found = docker("container", "inspect", container, check=False)
    return json.loads(found)[0] if found else None


def running(container: str) -> bool:
    found = inspect(container)
    return bool(found and found["State"]["Running"])


# --- The front door -------------------------------------------------------


def edge(command: dict) -> dict:
    answer = docker(
        "exec", EDGE, BINARY, "--edge-ctl", json.dumps(command), check=False, timeout=30
    )
    if not answer:
        raise Stop(UNEXPECTED, "front_door_unreachable")
    return json.loads(answer.splitlines()[-1])


def edge_status() -> dict:
    return edge({"do": "status"})


def switch(version: str) -> dict:
    return edge({"do": "switch", "name": version, "url": f"http://{version}:{PORT}"})


def probe(via: str, host: str, path: str) -> dict:
    """GET a version's path from inside its private network."""
    answer = docker(
        "exec", via, BINARY, "--probe", f"http://{host}:{PORT}{path}", check=False, timeout=15
    )
    try:
        return json.loads(answer.splitlines()[-1])
    except (IndexError, ValueError):
        return {"status": 0, "body": None}


def wait_healthy(via: str, version: str, timeout: float) -> dict:
    """The version's /health body, once it answers. Stops on exit or timeout."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        found = inspect(version)
        if not found or not found["State"]["Running"]:
            code = found["State"]["ExitCode"] if found else "?"
            raise Stop(REJECTED, "exited_at_start", f"exit code {code}")
        answer = probe(via, version, "/health")
        if answer["status"] == 200 and isinstance(answer["body"], dict):
            return answer["body"]
        time.sleep(0.5)
    raise Stop(REJECTED, "not_healthy_in_time", f"{timeout:.0f} s")


# --- Images and versions --------------------------------------------------


def image_id(image: str) -> str:
    found = docker("image", "inspect", "--format", "{{.Id}}", image, check=False)
    if not found:
        raise Stop(CANNOT_START, "image_not_found", image)
    return found


def image_commit(image: str) -> str:
    label = docker(
        "image", "inspect", "--format",
        '{{index .Config.Labels "org.opencontainers.image.revision"}}', image, check=False,
    )
    return label if re.fullmatch(r"[0-9a-f]{40}", label) else "unknown"


def short_id(image: str) -> str:
    commit = image_commit(image)
    return (commit if commit != "unknown" else image_id(image).removeprefix("sha256:"))[:12]


def versions() -> list[dict]:
    """Every version container of this installation, newest first."""
    names = docker(
        "ps", "-a", "--filter", f"label=chat-gateway.owner={OWNER}",
        "--filter", "label=chat-gateway.role=version", "--format", "{{.Names}}",
    ).split()
    found = [entry for name in names if (entry := inspect(name))]
    return sorted(found, key=lambda entry: entry["Created"], reverse=True)


def name_of(entry: dict) -> str:
    return entry["Name"].lstrip("/")


def remove_version(name: str) -> None:
    """Remove a stopped version this tool started, and its copy of the config."""
    docker("rm", "-f", name, check=False)
    docker(
        "run", "--rm", "--network", "none",
        "--mount", f"type=volume,source={CONFIG_VOLUME},target=/config",
        "alpine:3.22", "rm", "-f", f"/config/{name}.yaml", check=False,
    )


def failure_file(image: str) -> pathlib.Path:
    """`image` is a full image id."""
    return STATE_DIR / "failed" / f"{image.removeprefix('sha256:')[:32]}.json"


def remember_failure(image: str, stop: Stop) -> None:
    """So a repair loop cannot install the same broken image again and again."""
    path = failure_file(image)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps({
        "commit": image_commit(image), "reason": stop.reason, "detail": stop.detail,
        "at": int(time.time()),
    }))


# --- Checking a candidate away from the running version --------------------


@contextlib.contextmanager
def sandbox():
    """Throw-away volumes on a network without a way out."""
    base = f"{OWNER}-check-{os.getpid()}"
    env = {
        "CHAT_GATEWAY_NETWORK": base,
        "CHAT_GATEWAY_DATA_VOLUME": f"{base}-data",
        "CHAT_GATEWAY_SESSION_VOLUME": f"{base}-sessions",
        "CHAT_GATEWAY_KEY_VOLUME": f"{base}-key",
        "CHAT_GATEWAY_CONFIG_VOLUME": f"{base}-config",
        # A low weight: the running version gets the CPU first (#1874).
        "CHAT_GATEWAY_CPU_SHARES": "128",
        "CHAT_GATEWAY_MEMORY_LIMIT": os.environ.get("CHAT_GATEWAY_CHECK_MEMORY", "2g"),
        "CHAT_GATEWAY_MEMORY_SWAP_LIMIT": os.environ.get("CHAT_GATEWAY_CHECK_MEMORY", "2g"),
        "CHAT_GATEWAY_PROVIDER_RAW_CAPTURE": "0",
    }
    containers = [f"{base}-new", f"{base}-old"]
    try:
        docker("network", "create", "--internal", base)
        yield base, env, containers
    finally:
        docker("rm", "-f", *containers, check=False)
        docker("volume", "rm", *(env[key] for key in env if key.endswith("_VOLUME")), check=False)
        docker("network", "rm", base, check=False)


def check(image: str, previous: str | None, timeout: float) -> None:
    """Raise Stop(REJECTED) unless the image can take over from `previous`."""
    with sandbox() as (base, env, (new, old)):
        say("check: copying the data for the candidate")
        # Only reads the live files; the copy is deleted with the sandbox.
        docker("volume", "create", f"{base}-data")
        docker(
            "run", "--rm", "--network", "none", "--cpu-shares", "128",
            "--mount", f"type=volume,source={DATA_VOLUME},target=/live",
            "--mount", f"type=volume,source={base}-data,target=/app/data",
            "-e", "CHAT_GATEWAY_MEMORY_PATH=/live/conversations.sqlite3",
            image, "--snapshot-data", "/app/data", timeout=900,
        )
        say("check: starting the candidate without network access")
        helper("start-version", new, "check", CHAT_GATEWAY_IMAGE=image, **env)
        health = wait_healthy(new, new, timeout)
        commit = image_commit(image)
        built_from = (health.get("build") or {}).get("source_sha", "unknown")
        if commit != "unknown" and built_from != commit:
            raise Stop(REJECTED, "wrong_build", "the binary is not from the image's commit")
        if not (health.get("provider_leases") or {}).get("enabled"):
            raise Stop(REJECTED, "no_provider_leases", "two versions could not share providers")
        models = probe(new, new, "/v1/models")["status"]
        if models not in (200, 401):
            raise Stop(REJECTED, "api_not_answering", f"/v1/models answered {models}")
        if previous:
            # The way back must stay open: the candidate has migrated the copy,
            # and the version it replaces has to run on the result beside it.
            say("check: starting the previous version on the migrated data")
            helper("start-version", old, "check", CHAT_GATEWAY_IMAGE=previous, **env)
            try:
                wait_healthy(new, old, timeout)
            except Stop as stop:
                raise Stop(
                    REJECTED, "previous_version_cannot_open_migrated_data", stop.reason
                ) from stop
    say("check: passed")


# --- Watching a version that serves ----------------------------------------


def verdict(since: dict, now: dict, alive: bool, failed_probes: int) -> str | None:
    """Why the new version must be replaced, or None. Provider trouble alone
    (502, 503, 429) is no reason: it follows the account, not the version."""
    delta = {key: now[key] - since[key] for key in now if isinstance(now[key], int)}
    if not alive:
        return "stopped_or_restarted"
    if failed_probes >= 3:
        return "health_checks_fail"
    if delta["lost"] > 0:
        return "connections_lost"
    if delta["internal_errors"] >= 3 and delta["internal_errors"] * 5 > delta["requests"]:
        return "internal_errors"
    if delta["chat_failed"] >= 5 and delta["chat_ok"] == 0:
        return "no_chat_succeeds"
    return None


def watch(version: str, since: dict, seconds: float, chat_worked_before: bool) -> None:
    started = inspect(version)
    begun = started["State"]["StartedAt"] if started else ""
    failed, deadline = 0, time.monotonic() + seconds
    while True:
        found = inspect(version)
        alive = bool(
            found and found["State"]["Running"] and found["State"]["StartedAt"] == begun
        )
        failed = 0 if probe(EDGE, version, "/health")["status"] == 200 else failed + 1
        reason = verdict(since, edge_status()["versions"][version], alive, failed)
        if reason == "no_chat_succeeds" and not chat_worked_before:
            reason = None
        if reason:
            raise Stop(ROLLED_BACK, reason)
        if time.monotonic() >= deadline:
            return
        time.sleep(1)


def drain(version: str, limit: float) -> int:
    """Wait for the version's last request; the number still open at the limit."""
    deadline, told = time.monotonic() + limit, None
    while True:
        known = edge_status()["versions"].get(version)
        left = known["in_flight"] if known else 0
        if left == 0 or time.monotonic() >= deadline:
            return left
        if left != told:
            say(f"{version}: {left} request(s) still running")
            told = left
        time.sleep(0.5)


def retire(version: str, limit: float, grace: int = 60) -> int:
    """Stop a version after its last request. The container stays for a
    rollback."""
    left = drain(version, limit) if running(version) else 0
    docker("stop", "--time", str(grace), version, check=False, timeout=grace + 30)
    if left == 0:
        with contextlib.suppress(Stop):
            edge({"do": "forget", "name": version})
    return left


def clean_up(active: str, previous: str | None) -> None:
    """Finish what an interrupted upgrade left, and keep one version to go
    back to."""
    for entry in versions():
        name = name_of(entry)
        if name == active:
            continue
        if entry["State"]["Running"]:
            retire(name, 900)
        if name != previous:
            remove_version(name)


# --- Commands --------------------------------------------------------------


def require_edge() -> str:
    if not running(EDGE):
        raise Stop(CANNOT_START, "no_front_door", "run `scripts/upgrade.py adopt` first")
    active = edge_status()["active"]
    if not active:
        raise Stop(CANNOT_START, "no_active_version")
    return active


def start_beside(image: str, old: str, timeout: float) -> str:
    generation = edge_status()["generation"] + 1
    new = f"{OWNER}-v-{short_id(image)}-{generation}"
    remove_version(new)
    say(f"starting {new} beside {old}")
    helper("start-version", new, "version", CHAT_GATEWAY_IMAGE=image)
    try:
        wait_healthy(EDGE, new, timeout)
        ready = probe(EDGE, new, "/ready")["status"]
        if ready != 200 and probe(EDGE, old, "/ready")["status"] == 200:
            raise Stop(REJECTED, "not_ready", "the running version is ready, this one is not")
    except Stop:
        docker("stop", "--time", "10", new, check=False)
        remove_version(new)
        raise
    return new


def switch_and_watch(new: str, old: str, options) -> int:
    """Send new requests to `new`; go back to `old` if it turns out bad.
    Returns how many requests `old` still had at the drain limit."""
    before = edge_status()
    chat_worked = before["versions"].get(old, {}).get("chat_ok", 0) > 0
    after = switch(new)
    say(f"new requests go to {new}; {old} finishes {after['versions'][old]['in_flight']}")
    try:
        watch(new, after["versions"][new], options.watch, chat_worked)
    except Stop as stop:
        say(f"{new} is bad ({stop.reason}); new requests go back to {old}")
        switch(old)
        # One that crashes while it starts ignores the stop signal, and could
        # keep its providers until it is killed.
        left = retire(new, options.drain, grace=15)
        stop.detail = f"{left} request(s) cut" if left else stop.detail
        raise
    return retire(old, options.drain)


def deploy(options) -> dict:
    old = require_edge()
    image = image_id(options.image)
    current = inspect(old)
    result = {"commit": image_commit(image), "previous": old}
    if current and current["Image"] == image and not options.again:
        return {**result, "active": old, "note": "already active"}
    known = failure_file(image)
    if known.exists() and not options.retry:
        raise Stop(CANNOT_START, "failed_before", known.read_text())
    clean_up(old, previous_version(old))
    try:
        check(image, current["Image"] if current else None, options.start_timeout)
        new = start_beside(image, old, options.start_timeout)
        left = switch_and_watch(new, old, options)
    except Stop as stop:
        if stop.code in (REJECTED, ROLLED_BACK):
            remember_failure(image, stop)
        raise
    known.unlink(missing_ok=True)
    clean_up(new, old)
    return {**result, "active": new, "cut_requests": left}


def previous_version(active: str) -> str | None:
    """The newest other version that did not turn out bad."""
    return next(
        (
            name_of(entry) for entry in versions()
            if name_of(entry) != active and not failure_file(entry["Image"]).exists()
        ),
        None,
    )


def rollback(options) -> dict:
    bad = require_edge()
    back = previous_version(bad)
    if not back:
        raise Stop(CANNOT_START, "no_previous_version")
    say(f"starting {back}")
    docker("start", back)
    try:
        wait_healthy(EDGE, back, options.start_timeout)
    except Stop as stop:
        docker("stop", back, check=False)
        raise Stop(CANNOT_START, "previous_version_does_not_start", stop.reason) from stop
    left = switch_and_watch(back, bad, options)
    bad_image = (inspect(bad) or {}).get("Image")
    if bad_image:
        remember_failure(bad_image, Stop(ROLLED_BACK, "rolled_back_by_hand"))
    return {"active": back, "previous": bad, "cut_requests": left}


def open_requests_of_single_container() -> int:
    url = f"http://127.0.0.1:{PORT}/v1/audit/requests?limit=1"
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(url, timeout=5) as answer:
            return int(json.load(answer)["summary"]["in_flight"])
    except (OSError, ValueError, KeyError, TypeError):
        return 0


def adopt(options) -> dict:
    """The one move with a gap: a port cannot change owner while it is open."""
    if inspect(EDGE):
        raise Stop(CANNOT_START, "front_door_exists")
    image = image_id(options.image)
    single = inspect(OWNER)
    was_running = bool(single and single["State"]["Running"])
    check(image, single["Image"] if single else None, options.start_timeout)
    deadline = time.monotonic() + options.idle_wait
    while was_running and (left := open_requests_of_single_container()):
        if time.monotonic() >= deadline:
            raise Stop(CANNOT_START, "gateway_is_busy", f"{left} request(s) still running")
        say(f"waiting for {left} running request(s)")
        time.sleep(1)
    new = f"{OWNER}-v-{short_id(image)}-1"
    remove_version(new)
    say("moving the port to the front door")
    closed_at = time.monotonic()
    if was_running:
        docker("stop", "--time", "45", OWNER, timeout=60)
    try:
        # The front door listens first and holds requests until the version
        # answers, so the gap is only the change of the port's owner.
        helper("start-edge", CHAT_GATEWAY_IMAGE=options.edge_image or image)
        wait_for(lambda: edge_status()["ok"], 15)
        switch(new)
        gap = time.monotonic() - closed_at
        helper("start-version", new, "version", CHAT_GATEWAY_IMAGE=image)
        wait_healthy(EDGE, new, options.start_timeout)
    except Stop as stop:
        say("going back to the single container")
        docker("rm", "-f", EDGE, check=False)
        docker("volume", "rm", os.environ.get("CHAT_GATEWAY_EDGE_VOLUME", f"{OWNER}-edge"),
               check=False)
        remove_version(new)
        if was_running:
            docker("start", OWNER)
        raise Stop(ROLLED_BACK, stop.reason, stop.detail) from stop
    return {"active": new, "commit": image_commit(image), "port_closed_seconds": round(gap, 1),
            "note": f"container {OWNER} is stopped and kept as the way back" if single else ""}


def replace_front_door(options) -> dict:
    """For a change of the front door itself; the port closes for a moment."""
    active = require_edge()
    deadline = time.monotonic() + options.idle_wait
    while left := sum(v["in_flight"] for v in edge_status()["versions"].values()):
        if time.monotonic() >= deadline:
            raise Stop(CANNOT_START, "gateway_is_busy", f"{left} request(s) still running")
        time.sleep(0.2)
    before, closed_at = (inspect(EDGE) or {})["Image"], time.monotonic()
    docker("rm", "-f", EDGE)
    try:
        helper("start-edge", CHAT_GATEWAY_IMAGE=image_id(options.image))
        # The routes are in its volume, so the same version is active again.
        wait_for(lambda: edge_status()["active"] == active, 15)
    except Stop as stop:
        docker("rm", "-f", EDGE, check=False)
        helper("start-edge", CHAT_GATEWAY_IMAGE=before)
        raise Stop(ROLLED_BACK, stop.reason, stop.detail) from stop
    return {"active": active, "port_closed_seconds": round(time.monotonic() - closed_at, 1)}


def wait_for(condition, seconds: float) -> None:
    deadline = time.monotonic() + seconds
    while True:
        try:
            if condition():
                return
        except Stop:
            pass
        if time.monotonic() >= deadline:
            raise Stop(UNEXPECTED, "front_door_unreachable")
        time.sleep(0.1)


def build(options) -> dict:
    """Build a commit from its own checkout with a throttled builder."""
    def git(*args: str) -> str:
        done = subprocess.run(["git", "-C", str(ROOT), *args], capture_output=True, text=True,
                              check=False)
        if done.returncode != 0:
            raise Stop(CANNOT_START, "git_failed", done.stderr.strip()[-400:])
        return done.stdout.strip()

    commit = git("rev-parse", "--verify", f"{options.ref}^{{commit}}")
    image = f"chat-gateway-rs:{commit[:12]}"
    if not docker("buildx", "inspect", BUILDER, check=False):
        say(f"creating builder {BUILDER}: low CPU weight, {options.build_cpus} CPU(s), "
            f"{options.build_memory} memory")
        docker(
            "buildx", "create", "--name", BUILDER, "--driver", "docker-container",
            "--driver-opt", f"cpu-shares=64,cpu-period=100000,"
            f"cpu-quota={int(options.build_cpus * 100000)},"
            f"memory={options.build_memory},memory-swap={options.build_memory}",
        )
    checkout = STATE_DIR / "checkouts" / commit[:12]
    if checkout.exists():
        git("worktree", "remove", "--force", str(checkout))
    checkout.parent.mkdir(parents=True, exist_ok=True)
    git("worktree", "add", "--detach", str(checkout), commit)
    try:
        say(f"building {image}")
        done = subprocess.run(
            ["bash", str(checkout / "scripts" / "docker-run.sh"), "build"],
            env={**os.environ, "CHAT_GATEWAY_IMAGE": image, "BUILDX_BUILDER": BUILDER},
            stdout=sys.stderr, check=False,
        )
    finally:
        git("worktree", "remove", "--force", str(checkout))
    if done.returncode != 0:
        raise Stop(REJECTED, "build_failed")
    return {"image": image, "commit": commit}


def status(_options) -> dict:
    active = require_edge()
    state = edge_status()
    return {
        "active": active,
        "versions": [
            {
                "name": name_of(entry),
                "commit": image_commit(entry["Image"]),
                "running": entry["State"]["Running"],
                "active": name_of(entry) == active,
                **{key: value for key, value in state["versions"].get(name_of(entry), {}).items()
                   if key != "url"},
            }
            for entry in versions()
        ],
    }


def start_all(_options) -> dict:
    docker("start", EDGE)
    wait_for(lambda: edge_status()["ok"], 15)
    active = require_edge()
    docker("start", active)
    wait_healthy(EDGE, active, 120)
    return {"active": active}


def stop_all(_options) -> dict:
    docker("stop", EDGE, check=False, timeout=400)
    for entry in versions():
        if entry["State"]["Running"]:
            docker("stop", "--time", "60", name_of(entry), check=False)
    return {}


@contextlib.contextmanager
def one_at_a_time():
    STATE_DIR.mkdir(mode=0o700, parents=True, exist_ok=True)
    with open(STATE_DIR / "lock", "w", encoding="utf-8") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as error:
            raise Stop(CANNOT_START, "another_upgrade_is_running") from error
        yield


def parser() -> argparse.ArgumentParser:
    top = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    commands = top.add_subparsers(dest="command", required=True)

    def add(name: str, run, *groups: str) -> argparse.ArgumentParser:
        command = commands.add_parser(name)
        command.set_defaults(run=run)
        if "image" in groups:
            command.add_argument("--image", default=os.environ.get(
                "CHAT_GATEWAY_IMAGE", "chat-gateway-rs:local"))
        if "start" in groups:
            command.add_argument("--start-timeout", type=float, default=180,
                                 help="seconds a version may take to become healthy")
        if "switch" in groups:
            command.add_argument("--watch", type=float, default=120,
                                 help="seconds to watch the new version after the switch")
            command.add_argument("--drain", type=float, default=900,
                                 help="seconds the old version may take for its last requests")
            command.add_argument("--retry", action="store_true",
                                 help="install an image that failed before")
            command.add_argument("--again", action="store_true",
                                 help="replace the active version even by the same image")
        if "build" in groups:
            command.add_argument("--ref", default="HEAD", help="commit to build")
            command.add_argument("--build-cpus", type=float, default=2)
            command.add_argument("--build-memory", default="6g")
        return command

    first = add("adopt", adopt, "image", "start")
    first.add_argument("--idle-wait", type=float, default=600,
                       help="seconds to wait for running requests to end")
    first.add_argument("--edge-image", help="image of the front door (default: --image)")
    door = add("replace-front-door", replace_front_door, "image")
    door.add_argument("--idle-wait", type=float, default=600)
    add("build", build, "build")
    add("check", lambda options: check(
        image_id(options.image),
        (inspect(require_edge()) or {}).get("Image") if inspect(EDGE)
        else (inspect(OWNER) or {}).get("Image"),
        options.start_timeout) or {"commit": image_commit(options.image)}, "image", "start")
    add("deploy", deploy, "image", "start", "switch")

    def run(options) -> dict:
        built = build(options)
        options.image = built["image"]
        return deploy(options)

    add("run", run, "build", "start", "switch")
    add("rollback", rollback, "start", "switch")
    add("status", status)
    add("active", lambda _: {"active": require_edge()})
    add("start", start_all)
    add("stop", stop_all)
    return top


def main() -> int:
    options = parser().parse_args()
    reads_only = options.command in ("status", "active")
    try:
        with contextlib.nullcontext() if reads_only else one_at_a_time():
            result = options.run(options)
        code = DONE
    except Stop as stop:
        code = stop.code
        result = {"reason": stop.reason, "detail": stop.detail}
        if options.command == "active":
            print(stop.reason, file=sys.stderr)
            return code
    if options.command == "active":
        print(result["active"])
        return code
    print(json.dumps({"ok": code == DONE, "command": options.command, **result}))
    return code


if __name__ == "__main__":
    sys.exit(main())
