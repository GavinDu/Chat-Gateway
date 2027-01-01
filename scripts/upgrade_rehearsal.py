#!/usr/bin/env python3
"""Rehearse upgrades with real containers while clients never stop sending.

Uses the real front door and scripts/upgrade.py. The versions behind it are
first stand-ins that stream fake answers and can be made bad on purpose, then
the real gateway without providers. Everything has its own names, volumes and
port; the installed gateway is not touched.

  python3 scripts/upgrade_rehearsal.py --gateway-image chat-gateway-rs:ci
"""
from __future__ import annotations

import argparse
import collections
import http.client
import json
import os
import pathlib
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time

ROOT = pathlib.Path(__file__).resolve().parent.parent
FIXTURE = ROOT / "scripts" / "fixtures" / "stand_in_gateway.py"


def run(*command: str, env: dict | None = None, check: bool = True) -> subprocess.CompletedProcess:
    done = subprocess.run(command, env=env, capture_output=True, text=True, check=False)
    if check and done.returncode != 0:
        raise SystemExit(f"{' '.join(command[:4])} failed:\n{done.stdout}\n{done.stderr}")
    return done


class Load:
    """Clients that send the next request as soon as the last one ended."""

    def __init__(self, port: int, answers: tuple[float, ...], path: str = ""):
        self.port, self.path = port, path
        self.records: list[dict] = []
        self.stop = threading.Event()
        self.threads = [
            threading.Thread(target=self.client, args=(seconds,), daemon=True)
            for seconds in answers
        ]

    def __enter__(self):
        for thread in self.threads:
            thread.start()
        return self

    def __exit__(self, *_):
        self.stop.set()
        for thread in self.threads:
            thread.join(60)

    def client(self, seconds: float) -> None:
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=60)
        while not self.stop.is_set():
            record = {"start": time.monotonic(), "seconds": seconds, "version": None}
            try:
                if self.path:
                    connection.request("GET", self.path)
                else:
                    connection.request("POST", "/v1/chat/completions",
                                       json.dumps({"seconds": seconds}),
                                       {"Content-Type": "application/json"})
                reply = connection.getresponse()
                body = reply.read()
                record["version"] = reply.headers.get("x-gateway-served-by")
                whole = bool(self.path) or body.endswith(b"data: [DONE]\n\n")
                record["result"] = "ok" if reply.status == 200 and whole else f"http_{reply.status}"
            except ConnectionRefusedError:
                record["result"] = "refused"
            except (OSError, http.client.HTTPException) as error:
                record["result"] = f"cut_{type(error).__name__}"
            if record["result"] != "ok":
                connection.close()
                time.sleep(0.02)
            record["end"] = time.monotonic()
            self.records.append(record)

    def summary(self) -> dict:
        found = collections.defaultdict(collections.Counter)
        for record in self.records:
            found[record["version"] or "no version"][record["result"]] += 1
        return {version: dict(counts) for version, counts in found.items()}


class Installation:
    def __init__(self, label: str, config: str, edge_image: str):
        self.name = f"cg-rehearsal-{os.getpid()}-{label}"
        # Colima shares the home directory with Docker, not the usual TMPDIR.
        self.home = pathlib.Path(tempfile.mkdtemp(prefix=".cg-rehearsal-", dir=pathlib.Path.home()))
        (self.home / "config.yaml").write_text(config)
        with socket.socket() as free:
            free.bind(("127.0.0.1", 0))
            self.port = free.getsockname()[1]
        self.edge_image = edge_image
        self.env = {
            **os.environ, "PORT": str(self.port),
            "CHAT_GATEWAY_CONTAINER": self.name,
            "CHAT_GATEWAY_EDGE_CONTAINER": f"{self.name}-edge",
            "CHAT_GATEWAY_EDGE_VOLUME": f"{self.name}-edge",
            "CHAT_GATEWAY_DATA_VOLUME": f"{self.name}-data",
            "CHAT_GATEWAY_SESSION_VOLUME": f"{self.name}-sessions",
            "CHAT_GATEWAY_KEY_VOLUME": f"{self.name}-key",
            "CHAT_GATEWAY_CONFIG_VOLUME": f"{self.name}-config",
            "CHAT_GATEWAY_NETWORK": self.name,
            "CHAT_GATEWAY_CONFIG": str(self.home / "config.yaml"),
            "CHAT_GATEWAY_UPGRADE_DIR": str(self.home / "state"),
            "CHAT_GATEWAY_MEMORY_LIMIT": "1g", "CHAT_GATEWAY_MEMORY_SWAP_LIMIT": "1g",
            "CHAT_GATEWAY_CHECK_MEMORY": "1g",
        }

    def helper(self, *args: str, image: str) -> None:
        run("bash", str(ROOT / "scripts" / "docker-run.sh"), *args,
            env={**self.env, "CHAT_GATEWAY_IMAGE": image})

    def upgrade(self, *args: str, expect: int) -> dict:
        begun = time.monotonic()
        done = run(sys.executable, "-B", str(ROOT / "scripts" / "upgrade.py"), *args,
                   env=self.env, check=False)
        lines = done.stdout.strip().splitlines()
        result = json.loads(lines[-1]) if lines else {}
        print(f"  {args[0]}: exit {done.returncode}, {time.monotonic() - begun:.1f} s, "
              f"{result.get('reason') or result.get('active')}", flush=True)
        if done.returncode != expect:
            raise SystemExit(f"expected exit {expect}\n{done.stderr}\n{done.stdout}")
        return result

    def remove(self) -> None:
        names = run("docker", "ps", "-aq", "--filter", f"name=^/{self.name}", check=False).stdout
        if names.split():
            run("docker", "rm", "-f", *names.split(), check=False)
        volumes = run("docker", "volume", "ls", "-q", "--filter", f"name={self.name}").stdout
        if volumes.split():
            run("docker", "volume", "rm", *volumes.split(), check=False)
        run("docker", "network", "rm", self.name, check=False)
        shutil.rmtree(self.home, ignore_errors=True)


def stand_in(tag: str, base: str, commit: str, fault: str = "") -> str:
    image = f"cg-rehearsal:{tag}-{os.getpid()}"
    with tempfile.TemporaryDirectory(dir=pathlib.Path.home()) as context:
        shutil.copy(FIXTURE, pathlib.Path(context) / "gateway")
        (pathlib.Path(context) / "Dockerfile").write_text(
            f"FROM {base}\nCOPY --chmod=755 gateway /usr/local/bin/chat-gateway-rs\n"
            "RUN mkdir -p /app/data /app/sessions && chown -R 65532:65532 /app\n"
            f"USER 65532:65532\nENV STAND_IN_VERSION={commit} STAND_IN_FAULT={fault}\n"
            f"LABEL org.opencontainers.image.revision={commit}\n"
            'ENTRYPOINT ["/usr/local/bin/chat-gateway-rs"]\n'
        )
        run("docker", "build", "--quiet", "--tag", image, context)
    return image


def expect(condition: bool, text: str) -> None:
    print(f"  {'ok' if condition else 'FAILED'}: {text}", flush=True)
    if not condition:
        raise SystemExit(1)


def rehearse_stand_ins(gateway: str, base: str) -> dict:
    images = {
        "v1": stand_in("v1", base, "a" * 40), "v2": stand_in("v2", base, "b" * 40),
        "unhealthy": stand_in("unhealthy", base, "c" * 40, "never_healthy"),
        "schema": stand_in("schema", base, "d" * 40, "schema"),
        "crash": stand_in("crash", base, "e" * 40, "crash"),
        "errors": stand_in("errors", base, "f" * 40, "errors"),
    }
    site = Installation("fake", "stand-in\n", gateway)
    quick = ("--watch", "4", "--start-timeout", "6")
    try:
        print("single container, then the one move behind the front door")
        site.helper("start", image=images["v1"])
        with Load(site.port, (0.1, 0.1)) as load:
            time.sleep(1)
            adopted = site.upgrade("adopt", "--image", images["v1"], "--edge-image", gateway,
                                   "--start-timeout", "20", expect=0)
            time.sleep(1)
        down = [r for r in load.records if r["result"] != "ok"]
        gap = max(r["end"] for r in down) - min(r["start"] for r in down) if down else 0.0
        v1 = adopted["active"]

        print("upgrades under load: 6 short, 3 long and 1 reading client")
        with Load(site.port, (0.1, 0.1, 0.3, 0.5, 1, 1, 6, 6, 9)) as load, \
                Load(site.port, (0,), path="/v1/models") as reads:
            time.sleep(1)
            at_switch = time.monotonic()
            v2 = site.upgrade("deploy", "--image", images["v2"], *quick, expect=0)["active"]
            drained = time.monotonic()
            for bad, reason in (
                ("unhealthy", "not_healthy_in_time"),
                ("schema", "previous_version_cannot_open_migrated_data"),
            ):
                result = site.upgrade("deploy", "--image", images[bad], *quick, expect=3)
                expect(result["reason"] == reason, f"{bad} candidate rejected: {reason}")
            crash = site.upgrade("deploy", "--image", images["crash"], *quick, expect=4)
            errors = site.upgrade("deploy", "--image", images["errors"], *quick, expect=4)
            again = site.upgrade("deploy", "--image", images["crash"], *quick, expect=2)
            expect(again["reason"] == "failed_before", "a failed image is not installed again")
            time.sleep(1)
            status = site.upgrade("status", expect=0)
            expect(status["active"] == v2, "the good version is active after two rollbacks")
            back = site.upgrade("rollback", *quick, expect=0)["active"]
            time.sleep(0.5)
        good = [r for r in load.records if r["version"] in (v1, v2)]
        rest = [r for r in load.records if r["version"] not in (v1, v2)]
        bad_names = {r["version"] for r in rest}
        expect(back == v1, "a rollback by hand returns to the first version")
        expect(not [r for r in load.records if r["result"] == "refused"],
               "no connection was refused")
        expect(all(r["result"] == "ok" for r in good),
               f"all {len(good)} answers from good versions arrived whole")
        # Only requests that a deliberately broken version had accepted fail.
        expect(all(name is None or "-v-eeee" in name or "-v-ffff" in name for name in bad_names),
               f"the other {len(rest)} requests were on the two broken versions")
        across = [r for r in good if r["version"] == v1 and r["start"] < drained
                  and r["end"] > at_switch and r["seconds"] >= 6]
        expect(bool(across), f"{len(across)} long answers ran across the first switch")
        unhealthy = [r for r in load.records if r["version"] and
                     ("-v-cccc" in r["version"] or "-v-dddd" in r["version"])]
        expect(not unhealthy, "rejected candidates never got a request")
        cut = [r for r in reads.records if r["result"] != "ok" and r["version"] in (v1, v2)]
        expect(not cut, f"all reads from good versions succeeded: {reads.summary()}")
        return {
            "first_move": {"port_closed_seconds": round(gap, 2), "failed_requests": len(down)},
            "requests": load.summary(), "reads": reads.summary(),
            "crash_reason": crash["reason"], "errors_reason": errors["reason"],
        }
    finally:
        site.remove()
        run("docker", "image", "rm", *images.values(), check=False)


def rehearse_gateway(gateway: str, installed: str) -> dict:
    example = (ROOT / "config.example.yaml").read_text()
    config, changed = re.subn(r"(?m)^(  - name: manus\n    enabled: )true$", r"\1false", example)
    if changed != 1:
        raise SystemExit("config.example.yaml no longer matches this rehearsal")
    site = Installation("real", config, gateway)
    try:
        print("the real gateway image, without providers")
        site.helper("start", image=installed)
        first = site.upgrade("adopt", "--image", gateway, expect=0)["active"]
        with Load(site.port, (0, 0, 0), path="/v1/conversations") as load:
            time.sleep(1)
            second = site.upgrade("deploy", "--image", gateway, "--again", "--watch", "5",
                                  expect=0)["active"]
            time.sleep(0.5)
        # The helper's commands reach the active version through the front
        # door, the extension's relay routes included.
        for command in ("status", "pairing-code", "manus-runtime-status"):
            site.helper(command, image=gateway)
        served = load.summary()
        expect(set(served) == {first, second}, "both versions served requests")
        expect(all(r["result"] == "ok" for r in load.records),
               f"all {len(load.records)} requests succeeded through the switch")
        ports = run("docker", "ps", "--filter", f"name=^/{site.name}", "--format",
                    "{{.Names}} {{.Ports}}").stdout
        published = [line for line in ports.splitlines() if "->" in line]
        expect(len(published) == 1 and f"127.0.0.1:{site.port}->" in published[0]
               and "0.0.0.0" not in published[0], "one port, on loopback, by the front door")
        return {"requests": served}
    finally:
        site.remove()


def main() -> None:
    options = argparse.ArgumentParser(description=__doc__)
    options.add_argument("--gateway-image", required=True)
    options.add_argument("--installed-image",
                         help="older gateway image to move behind the front door")
    options.add_argument("--only", choices=("stand-ins", "gateway"))
    options.add_argument("--python-image", default="python:3.13-alpine",
                         help="base of the stand-in versions")
    chosen = options.parse_args()
    report = {}
    if chosen.only != "gateway":
        report["stand_ins"] = rehearse_stand_ins(chosen.gateway_image, chosen.python_image)
    if chosen.only != "stand-ins":
        report["gateway"] = rehearse_gateway(
            chosen.gateway_image, chosen.installed_image or chosen.gateway_image
        )
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
