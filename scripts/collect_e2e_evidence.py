#!/usr/bin/env python3
"""Collect a private, reconstructable Chat Gateway E2E evidence snapshot.

The collector reads only gateway observability/export endpoints. It never
starts/stops a gateway, submits prompts, reads provider sessions, or changes
conversation state. Captured request/response/conversation content is private.
"""
from __future__ import annotations

import argparse
import datetime as dt
import ipaddress
import json
import os
import platform
import re
import sys
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

VERSION = "1.0"
PROVIDERS = ("chatgpt", "metaai", "claude", "gemini", "grok", "mistral",
             "perplexity", "qwen", "manus", "lumo")
SAFE_ID = re.compile(r"^[A-Za-z0-9_-]{8,128}$")


class CaptureError(Exception):
    pass


class NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


class GatewayClient:
    def __init__(self, base_url: str, api_key: str | None, timeout: float):
        self.base_url = base_url.rstrip("/")
        self.timeout = timeout
        self.headers = {"Accept": "application/json"}
        self.opener = urllib.request.build_opener(NoRedirectHandler)
        if api_key:
            self.headers["Authorization"] = f"Bearer {api_key}"

    def get(self, path: str, *, json_response: bool = True):
        url = self.base_url + path
        request = urllib.request.Request(url, headers=self.headers, method="GET")
        try:
            with self.opener.open(request, timeout=self.timeout) as response:
                body = response.read()
                if json_response:
                    try:
                        return json.loads(body.decode("utf-8"))
                    except (UnicodeDecodeError, json.JSONDecodeError):
                        raise CaptureError("invalid_json_response") from None
                return body.decode("utf-8", errors="replace")
        except urllib.error.HTTPError as exc:
            raise CaptureError(f"http_{exc.code}") from None
        except (urllib.error.URLError, TimeoutError, OSError):
            raise CaptureError("connection_or_timeout") from None


def write_json(path: Path, value) -> None:
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n",
                    encoding="utf-8")
    os.chmod(path, 0o600)


def nearest_rank(values: list[int], percentile: int):
    if not values:
        return None
    ordered = sorted(values)
    index = max(0, (percentile * len(ordered) + 99) // 100 - 1)
    return ordered[index]


def summarize_audit(requests: list[dict], details: list[dict]) -> dict:
    by_provider = {
        provider: {"requests": 0, "answered": 0, "unanswered": 0,
                   "attempts": 0, "attempt_failures": 0, "durations_ms": []}
        for provider in PROVIDERS
    }
    for request in requests:
        provider = request.get("provider")
        if provider not in by_provider:
            continue
        row = by_provider[provider]
        row["requests"] += 1
        row["answered"] += int(bool(request.get("answered")))
        row["unanswered"] += int(not bool(request.get("answered")))
        duration = request.get("duration_ms")
        if isinstance(duration, int):
            row["durations_ms"].append(duration)

    for detail in details:
        for span in detail.get("spans", []):
            provider = span.get("provider")
            if provider not in by_provider:
                continue
            name = span.get("name")
            if name == "attempt_dispatched":
                by_provider[provider]["attempts"] += 1
            elif name == "attempt_failed":
                by_provider[provider]["attempt_failures"] += 1

    for row in by_provider.values():
        samples = row.pop("durations_ms")
        row["duration_sample_count"] = len(samples)
        row["duration_p50_ms"] = nearest_rank(samples, 50)
        row["duration_p95_ms"] = nearest_rank(samples, 95)
        row["answered_rate"] = (
            round(row["answered"] / row["requests"], 4) if row["requests"] else None
        )

    return {
        "request_count": len(requests),
        "detail_count": len(details),
        "provider_summary": by_provider,
        "latency_method": "nearest-rank over captured request duration_ms; "
                          "request-level, not provider-attempt or client-render latency",
    }


def safe_id(value) -> str:
    text = str(value or "")
    if not SAFE_ID.fullmatch(text):
        raise CaptureError("unsafe_or_missing_resource_id")
    return text


def local_or_explicit_remote(url: str, allow_remote: bool) -> None:
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme not in ("http", "https") or not parsed.hostname:
        raise CaptureError("base_url_must_be_http_or_https")
    if parsed.username or parsed.password or parsed.query or parsed.fragment:
        raise CaptureError("base_url_must_not_contain_credentials_or_query")
    host = parsed.hostname.lower()
    local = host == "localhost"
    try:
        local = local or ipaddress.ip_address(host).is_loopback
    except ValueError:
        pass
    if not local and not allow_remote:
        raise CaptureError("remote_target_requires_explicit_allow_remote")


def capture(args) -> Path:
    os.umask(0o077)
    local_or_explicit_remote(args.base_url, args.allow_remote)
    output_root = Path(args.output)
    if output_root.exists() and output_root.is_symlink():
        raise CaptureError("output_directory_must_not_be_symlink")
    output_root.mkdir(parents=True, exist_ok=True, mode=0o700)
    os.chmod(output_root, 0o700)

    run_id = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%S.%fZ")
    run_dir = output_root / run_id
    run_dir.mkdir(mode=0o700)
    os.chmod(run_dir, 0o700)

    client = GatewayClient(args.base_url, os.environ.get("CHAT_GATEWAY_API_KEY"),
                           args.timeout)
    manifest = {
        "collector_version": VERSION,
        "captured_at_utc": dt.datetime.now(dt.timezone.utc).isoformat(),
        "gateway_origin": urllib.parse.urlunparse(
            (*urllib.parse.urlparse(args.base_url)[:2], "", "", "", "")
        ),
        "operator_label": args.label,
        "expected_commit": args.commit or None,
        "config_label": args.config_label or None,
        "collector_runtime": {
            "python": platform.python_version(),
            "os": platform.system(),
            "architecture": platform.machine(),
        },
        "sources": {},
        "warnings": [
            "This is a point-in-time snapshot; /metrics counters are process-lifetime "
            "counters, not interval rates. Audit pagination can race with concurrent "
            "requests or retention sweeps.",
            "Audit content and conversation exports may contain sensitive prompts, "
            "responses, personal data, or proprietary source code.",
        ],
    }

    for name, path, json_response in (
        ("health", "/health", True),
        ("readiness", "/ready", True),
        ("models", "/v1/models", True),
        ("metrics", "/metrics", False),
    ):
        try:
            value = client.get(path, json_response=json_response)
            target = run_dir / ("metrics.prom" if name == "metrics" else f"{name}.json")
            if json_response:
                write_json(target, value)
            else:
                target.write_text(value, encoding="utf-8")
                os.chmod(target, 0o600)
            manifest["sources"][name] = {"status": "captured", "file": target.name}
        except CaptureError as exc:
            manifest["sources"][name] = {"status": "unavailable", "reason": str(exc)}

    audit_requests: list[dict] = []
    audit_details: list[dict] = []
    try:
        offset = 0
        audit_summary = None
        while True:
            query = {"limit": 1000, "offset": offset}
            if args.since_ms is not None:
                query["since_ms"] = args.since_ms
            page = client.get("/v1/audit/requests?" + urllib.parse.urlencode(query))
            audit_summary = page.get("summary", audit_summary)
            rows = page.get("requests", [])
            audit_requests.extend(rows)
            details_dir = run_dir / "audit" / "requests"
            for item in rows:
                request_id = item.get("request_id")
                try:
                    request_id = safe_id(request_id)
                    detail = client.get("/v1/audit/requests/" + urllib.parse.quote(request_id))
                    write_json(details_dir / f"{request_id}.json", detail)
                    audit_details.append(detail)
                except CaptureError as exc:
                    manifest.setdefault("record_errors", []).append({
                        "source": "audit_detail", "resource_id": str(request_id)[:128],
                        "reason": str(exc)
                    })
            offset += len(rows)
            if len(rows) < 1000:
                break
        write_json(run_dir / "audit" / "index.json", {
            "summary": audit_summary, "requests": audit_requests
        })
        total = audit_summary.get("total") if audit_summary else None
        request_ids = [row.get("request_id") for row in audit_requests]
        unique_ids = {value for value in request_ids if isinstance(value, str)}
        duplicate_count = len(request_ids) - len(unique_ids)
        manifest["sources"]["audit"] = {
            "status": "captured",
            "listed": len(audit_requests),
            "unique_request_ids": len(unique_ids),
            "duplicate_rows": duplicate_count,
            "details": len(audit_details),
            "reported_total_since_filter": total,
            "complete": (total is None or total == len(unique_ids))
                        and duplicate_count == 0
                        and len(audit_details) == len(unique_ids),
            "page_size": 1000,
        }
        if duplicate_count or (total is not None and total != len(unique_ids)):
            manifest["warnings"].append(
                "Audit pagination did not match the server-reported unique record count; "
                "the export may have raced with retention or concurrent writes."
            )
    except CaptureError as exc:
        manifest["sources"]["audit"] = {"status": "unavailable", "reason": str(exc)}

    conversation_count = 0
    if not args.skip_conversations:
        try:
            offset = 0
            conversation_rows = []
            while True:
                page = client.get(
                    "/v1/conversations?" + urllib.parse.urlencode(
                        {"limit": 100, "offset": offset}
                    )
                )
                rows = page.get("data", [])
                conversation_rows.extend(rows)
                if len(rows) < 100:
                    break
                offset += len(rows)
            write_json(run_dir / "conversations" / "index.json", {
                "count": len(conversation_rows), "conversations": conversation_rows
            })
            for row in conversation_rows:
                conversation_id = row.get("conversation_id") or row.get("id")
                try:
                    conversation_id = safe_id(conversation_id)
                    conversation = client.get(
                        "/v1/conversations/" + urllib.parse.quote(conversation_id)
                    )
                    write_json(
                        run_dir / "conversations" / f"{conversation_id}.json",
                        conversation,
                    )
                    conversation_count += 1
                except CaptureError as exc:
                    manifest.setdefault("record_errors", []).append({
                        "source": "conversation_export", "resource_id": str(conversation_id)[:128],
                        "reason": str(exc)
                    })
            manifest["sources"]["conversations"] = {
                "status": "captured",
                "listed": len(conversation_rows),
                "exported": conversation_count,
                "complete": conversation_count == len(conversation_rows),
            }
        except CaptureError as exc:
            manifest["sources"]["conversations"] = {
                "status": "unavailable", "reason": str(exc)
            }
    else:
        manifest["sources"]["conversations"] = {"status": "skipped_by_operator"}

    write_json(run_dir / "summary.json", summarize_audit(audit_requests, audit_details))
    manifest["content_capture"] = (
        "Audit detail records include captured request/response bodies when "
        "audit.capture_content is enabled; conversation files contain full history."
    )
    write_json(run_dir / "manifest.json", manifest)
    return run_dir


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-url", default=os.environ.get(
        "CHAT_GATEWAY_URL", "http://127.0.0.1:8080"))
    parser.add_argument("--output", default="e2e/private/runs")
    parser.add_argument("--since-ms", type=int,
                        help="Only include audit requests at/after this Unix epoch ms.")
    parser.add_argument("--timeout", type=float, default=30.0)
    parser.add_argument("--label", default="manual-e2e")
    parser.add_argument("--commit", help="Expected/observed gateway commit label.")
    parser.add_argument("--config-label", help="Non-secret config revision label.")
    parser.add_argument("--allow-remote", action="store_true",
                        help="Explicitly allow a non-loopback gateway origin.")
    parser.add_argument("--skip-conversations", action="store_true")
    args = parser.parse_args()
    if args.since_ms is not None and args.since_ms < 0:
        parser.error("--since-ms must be non-negative")
    try:
        run_dir = capture(args)
    except CaptureError as exc:
        print(f"evidence collection failed: {exc}", file=sys.stderr)
        return 2
    print(f"evidence_dir={run_dir}")
    print("privacy=owner-private; do not commit or upload this directory")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
