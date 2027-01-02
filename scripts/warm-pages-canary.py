#!/usr/bin/env python3
"""Judge warm-page isolation from audit spans, not from model text.

Sends N fresh chats, then reads GET /v1/audit/requests/<id> and scores each
attempt from browser_setup fields only.
"""
from __future__ import annotations

import argparse
import json
import os
import sys
import urllib.error
import urllib.request
import uuid


def headers(api_key: str) -> dict[str, str]:
    result = {"Accept": "application/json", "Content-Type": "application/json"}
    if api_key:
        result["Authorization"] = f"Bearer {api_key}"
    return result


def request_json(url: str, api_key: str, payload: dict | None, timeout: int) -> tuple[int, dict, str]:
    data = None if payload is None else json.dumps(payload).encode()
    req = urllib.request.Request(
        url,
        data=data,
        headers=headers(api_key),
        method="GET" if payload is None else "POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as response:
            body = response.read().decode()
            request_id = response.headers.get("x-request-id") or response.headers.get(
                "x-chat-gateway-request-id", ""
            )
            parsed = json.loads(body) if body else {}
            return response.status, parsed, request_id
    except urllib.error.HTTPError as error:
        body = error.read().decode()
        request_id = error.headers.get("x-request-id") or error.headers.get(
            "x-chat-gateway-request-id", ""
        )
        try:
            parsed = json.loads(body) if body else {}
        except json.JSONDecodeError:
            parsed = {"error": body[:200]}
        return error.code, parsed, request_id


def browser_setup(record: dict) -> dict:
    spans = record.get("spans") or record.get("record", {}).get("spans") or []
    for span in spans:
        if span.get("name") == "browser_setup":
            return span.get("attrs") or {}
    return {}


def judge(status: int, attrs: dict, answer: str = "", token: str = "") -> tuple[bool, str]:
    if status == 424:
        return False, "delivery_unknown"
    if status == 429:
        return False, "rate_limit"
    if status < 200 or status >= 300:
        return False, f"http_{status}"
    if not attrs:
        return False, "browser_setup_missing"
    if attrs.get("leak_blocked") is True or attrs.get("page_leak") is True:
        return False, "leak_blocked" if attrs.get("leak_blocked") else "page_leak"
    leftover = attrs.get("pre_submit_leftover_turns")
    if leftover is None or leftover > 0:
        return False, "leftover_turns"
    user_turns = attrs.get("post_response_user_turns")
    assistant_turns = attrs.get("post_response_assistant_turns")
    if user_turns == 0 and assistant_turns == 0:
        return False, "turn_probe_blind"
    if attrs.get("fresh_chat") is True:
        if attrs.get("reset_method") == "in_page_new_chat" and attrs.get("request_new_conversation") is not True:
            return False, "request_not_new"
        pre = attrs.get("pre_reset_conversation_id")
        post = attrs.get("post_submit_conversation_id")
        if not post:
            return False, "conversation_id_missing"
        if pre and post and pre == post:
            return False, "conversation_reused"
        if token and token not in answer:
            return False, "answer_token"
    return True, "ok"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-url", default=os.environ.get("CHAT_GATEWAY_URL", "http://127.0.0.1:8080"))
    parser.add_argument(
        "--model",
        default=os.environ.get("CANARY_CHATGPT_MODEL", "chatgpt"),
        help="Model id: chatgpt, meta-ai, gemini, or lumo. metaai is accepted as an alias for meta-ai.",
    )
    parser.add_argument("--count", type=int, default=5)
    parser.add_argument("--timeout", type=int, default=180)
    args = parser.parse_args()
    if args.model == "metaai":
        args.model = "meta-ai"
    api_key = os.environ.get("CHAT_GATEWAY_API_KEY", "")
    base = args.base_url.rstrip("/")

    rows = []
    failed = False
    for index in range(1, args.count + 1):
        token = f"warm-canary-{index}-{uuid.uuid4().hex[:8]}"
        status, body, request_id = request_json(
            f"{base}/v1/chat/completions",
            api_key,
            {
                "model": args.model,
                "stream": False,
                "messages": [{"role": "user", "content": f"Reply with exactly this token and nothing else: {token}"}],
            },
            args.timeout,
        )
        if not request_id:
            request_id = str(body.get("id") or "")
        audit_status, record, _ = request_json(
            f"{base}/v1/audit/requests/{request_id}",
            api_key,
            None,
            30,
        )
        attrs = browser_setup(record if audit_status == 200 else {})
        answer = ""
        try:
            answer = body["choices"][0]["message"]["content"] or ""
        except (KeyError, IndexError, TypeError):
            answer = ""
        passed, reason = judge(status, attrs, answer, token)
        failed = failed or not passed
        rows.append(
            (
                index,
                "PASS" if passed else "FAIL",
                reason,
                status,
                attrs.get("reset_method"),
                attrs.get("reset_fallback_reason"),
                attrs.get("page_leak"),
                attrs.get("pre_submit_leftover_turns"),
                attrs.get("post_response_user_turns"),
                attrs.get("post_response_assistant_turns"),
                attrs.get("pre_reset_conversation_id"),
                attrs.get("post_submit_conversation_id"),
                request_id,
            )
        )

    print(
        "n  result  reason  http  reset  fallback  leak  leftover  user  asst  pre_id  post_id  request"
    )
    for row in rows:
        print("  ".join("" if value is None else str(value) for value in row))
    print("FAIL" if failed else "PASS")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
