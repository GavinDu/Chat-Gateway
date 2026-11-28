#!/usr/bin/env python3
"""Opt-in JSON-first installed gateway smoke matrix.

By default only ChatGPT and Meta AI are tested; six other providers are
explicitly deferred until the owner changes the selection. The report always
contains all eight provider rows.

No owner session is accessed unless --execute is supplied. The output is
redacted metadata only: never print response bodies, prompts, model IDs,
authentication material, conversation IDs or arbitrary upstream errors.
The default checks one fresh JSON turn, then a fresh SSE turn per provider.
An explicit --execute --repeat also checks two distinct JSON prompts inside one
new conversation; it does not certify restart or cross-provider continuity.
"""
from __future__ import annotations

import argparse
import datetime
import json
import os
import re
import time
import urllib.error
import urllib.request
import uuid

from live_provider_canary import (
    MAX_SSE_CONTENT_BYTES, MAX_SSE_STREAM_BYTES, _NoRedirect,
    bounded_sse_lines, consume_sse, gateway_headers, validate_canary_target,
)

PROVIDERS = (
    "chatgpt", "metaai", "gemini", "claude", "grok", "qwen",
    "perplexity", "mistral",
)
FOCUS_PROVIDERS = ("chatgpt", "metaai")
PROMPT = "Reply exactly OK"
SECOND_PROMPT = "Reply exactly TWO"
MAX_JSON_BYTES = 262_144
SHA_PATTERN = re.compile(r"^[0-9a-f]{40}$")
BUILD_TIME_PATTERN = re.compile(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$")
FIXED_CATEGORIES = frozenset({
    "invalid_json", "wrong_provider", "wrong_conversation",
    "missing_request_id", "unexpected_answer", "incomplete_finish",
    "sse_incomplete", "invalid_models", "gateway_not_ready",
    "gateway_unreachable", "response_too_large", "invalid_response",
    "invalid_header", "invalid_gateway_url", "invalid_selection",
    "invalid_expected_source_sha", "source_sha_mismatch",
    "reused_request_id",
})


class SmokeFailure(Exception):
    """A fixed safe code; upstream text must never enter this exception."""

    def __init__(self, category: str, request_id: str | None = None):
        self.category = category
        # Only the runner's canonical response-header ID can be published.
        # The constructor is deliberately not an attribution/attestation check.
        self.request_id = request_id
        super().__init__(category)


def _request_id(headers) -> str | None:
    # Even an HTTP error's response headers are untrusted. Never parse or
    # echo an unbounded header or an exception raised by an invalid wrapper.
    try:
        raw = headers.get("X-Request-Id")
    except (AttributeError, TypeError, ValueError):
        return None
    if not isinstance(raw, str) or len(raw) != 36:
        return None
    try:
        parsed = uuid.UUID(raw)
    except (ValueError, AttributeError):
        return None
    # A gateway-generated request ID must not be a nil/normalized/foreign
    # spelling. Never echo untrusted header data into a diagnostic report.
    canonical = str(parsed)
    return canonical if parsed.int != 0 and canonical == raw else None


def _read_limited(response, maximum=MAX_JSON_BYTES) -> bytes:
    body = response.read(maximum + 1)
    if len(body) > maximum:
        raise SmokeFailure("response_too_large")
    return body


def _json_document(blob: bytes) -> dict:
    try:
        parsed = json.loads(blob.decode("utf-8"))
    except (ValueError, UnicodeDecodeError):
        raise SmokeFailure("invalid_json") from None
    if not isinstance(parsed, dict):
        raise SmokeFailure("invalid_response")
    return parsed


def _safe_error(error: Exception) -> str:
    if isinstance(error, SmokeFailure):
        return error.category if error.category in FIXED_CATEGORIES else "invalid_response"
    if isinstance(error, urllib.error.HTTPError):
        code = error.code
        return f"http_{code}" if isinstance(code, int) and 400 <= code <= 599 else "http_error"
    if isinstance(error, (urllib.error.URLError, TimeoutError, OSError)):
        return "gateway_unreachable"
    return "invalid_response"


def _failed_http_attempt(error: Exception) -> dict:
    """Redacted failure with gateway correlation only when source headers prove it.

    urllib raises HTTPError on 4xx/5xx before _call can inspect the ordinary
    response headers. Those headers may still contain a genuine gateway UUID,
    which is needed to join a 502 with owner-safe server diagnostics. Neither
    error bodies nor raw URLs/headers are consumed or reflected.
    """
    result = {"status": "failed", "category": _safe_error(error)}
    if isinstance(error, urllib.error.HTTPError):
        request_id = _request_id(error.headers)
    elif isinstance(error, SmokeFailure):
        request_id = _request_id({"X-Request-Id": error.request_id})
    else:
        request_id = None
    if request_id is not None:
        result["request_id"] = request_id
    return result


def _identity(health: dict) -> dict:
    # Only compile-time /health.build fields can identify the running binary.
    # Never infer the installed SHA from the source checkout or reflect arbitrary
    # server strings, URLs, environment data, tokens, or account identifiers.
    out = {"health": "ok" if health.get("status") == "ok" else "unverified",
           "source_sha": "unknown", "build_timestamp_utc": "unknown"}
    build = health.get("build")
    if not isinstance(build, dict):
        return out
    sha = build.get("source_sha")
    if isinstance(sha, str) and SHA_PATTERN.fullmatch(sha):
        out["source_sha"] = sha
    timestamp = build.get("build_timestamp_utc")
    if isinstance(timestamp, str) and BUILD_TIME_PATTERN.fullmatch(timestamp):
        try:
            observed = datetime.datetime.strptime(timestamp, "%Y-%m-%dT%H:%M:%SZ")
            if observed.strftime("%Y-%m-%dT%H:%M:%SZ") == timestamp:
                out["build_timestamp_utc"] = timestamp
        except ValueError:
            pass
    return out


def model_inventory(models: dict) -> dict[str, str]:
    items = models.get("data")
    if not isinstance(items, list) or len(items) > 1024:
        raise SmokeFailure("invalid_models")
    found = {}
    # Model IDs are never included in the metadata report.
    for item in items:
        if not isinstance(item, dict):
            continue
        owner, model = item.get("owned_by"), item.get("id")
        if (owner in PROVIDERS and isinstance(model, str)
                and 0 < len(model) <= 256 and owner not in found):
            found[owner] = model
    return found


def validate_json(payload: dict, headers, provider: str, conversation_id: str,
                  expected_answer: str = "OK") -> None:
    if headers.get("X-Gateway-Provider", "").lower() != provider:
        raise SmokeFailure("wrong_provider")
    if headers.get("X-Conversation-Id") != conversation_id:
        raise SmokeFailure("wrong_conversation")
    if _request_id(headers) is None:
        raise SmokeFailure("missing_request_id")
    choices = payload.get("choices")
    if not isinstance(choices, list) or len(choices) != 1:
        raise SmokeFailure("invalid_response")
    choice = choices[0]
    if not isinstance(choice, dict) or choice.get("finish_reason") != "stop":
        raise SmokeFailure("incomplete_finish")
    message = choice.get("message")
    if not isinstance(message, dict) or message.get("role") != "assistant":
        raise SmokeFailure("invalid_response")
    # A different or stale response must never pass; only exact marker text.
    if message.get("content") != expected_answer:
        raise SmokeFailure("unexpected_answer")


def validate_sse(parsed: dict, headers, provider: str, conversation_id: str,
                 expected_answer: str = "OK") -> None:
    if headers.get("X-Gateway-Provider", "").lower() != provider:
        raise SmokeFailure("wrong_provider")
    if headers.get("X-Conversation-Id") != conversation_id:
        raise SmokeFailure("wrong_conversation")
    if _request_id(headers) is None:
        raise SmokeFailure("missing_request_id")
    if parsed["provider_error"] or not parsed["saw_done"]:
        raise SmokeFailure("sse_incomplete")
    if parsed["content"] != expected_answer:
        raise SmokeFailure("unexpected_answer")


def _call(base_url: str, api_key: str, model: str, provider: str,
          stream: bool, timeout: int, opener,
          conversation_id: str | None = None, prompt: str = PROMPT,
          expected_answer: str = "OK") -> dict:
    conversation_id = conversation_id or str(uuid.uuid4())
    body = json.dumps({
        "model": model, "stream": stream,
        "messages": [{"role": "user", "content": prompt}],
    }, separators=(",", ":")).encode("utf-8")
    headers = gateway_headers(
        api_key, "text/event-stream" if stream else "application/json"
    )
    headers["Content-Type"] = "application/json"
    headers["X-Conversation-Id"] = conversation_id
    req = urllib.request.Request(
        base_url.rstrip("/") + "/v1/chat/completions",
        data=body, headers=headers, method="POST",
    )
    start = time.monotonic()
    with opener.open(req, timeout=timeout) as response:
        request_id = _request_id(response.headers)
        if not 200 <= response.status < 300:
            raise SmokeFailure("invalid_response")
        try:
            if stream:
                parsed = consume_sse(bounded_sse_lines(response), start)
                validate_sse(parsed, response.headers, provider, conversation_id,
                             expected_answer)
            else:
                parsed = _json_document(_read_limited(response))
                validate_json(parsed, response.headers, provider, conversation_id,
                              expected_answer)
        except Exception as error:
            # Response headers have already arrived. Retain only their safe
            # canonical correlation UUID when validation/body read fails;
            # never serialize the upstream body or exception details.
            if request_id is not None:
                raise SmokeFailure(_safe_error(error), request_id) from None
            raise
    # Keep only a canonical UUID and bounded timing; never store parsed content.
    return {
        "status": "passed", "request_id": request_id,
        "duration_ms": min(600_000, max(0, int((time.monotonic() - start) * 1000))),
    }



def _two_turn_json(base_url: str, api_key: str, model: str, provider: str,
                   timeout: int, opener) -> dict:
    """Two different expected answers in a fresh shared conversation.

    The conversation UUID is never emitted; the two request IDs are safe
    canonical gateway-generated correlation handles, not credentials.
    This runs only after the owner's explicit --execute --repeat opt-in.
    """
    conversation_id = str(uuid.uuid4())
    first = _call(base_url, api_key, model, provider, False, timeout, opener,
                  conversation_id=conversation_id, prompt=PROMPT,
                  expected_answer="OK")
    second = _call(base_url, api_key, model, provider, False, timeout, opener,
                   conversation_id=conversation_id, prompt=SECOND_PROMPT,
                   expected_answer="TWO")
    if first["request_id"] == second["request_id"]:
        raise SmokeFailure("reused_request_id")
    return {
        "status": "passed",
        "first_request_id": first["request_id"],
        "second_request_id": second["request_id"],
        "duration_ms": min(600_000, first["duration_ms"] + second["duration_ms"]),
    }

def _skipped(reason: str) -> dict:
    return {"status": "skipped", "reason": reason}


def parse_selected_providers(raw: str) -> tuple[str, ...]:
    # A fixed allowlist prevents accidental provider access. The owner must
    # explicitly name each deferred provider when resuming its investigation.
    selected = tuple(part.strip() for part in raw.split(","))
    if (not selected or any(part not in PROVIDERS for part in selected)
            or len(set(selected)) != len(selected)):
        raise SmokeFailure("invalid_selection")
    return selected


def run_matrix(
    models: dict[str, str], sender,
    selected_providers: tuple[str, ...] = FOCUS_PROVIDERS,
    repeat_sender=None,
) -> list[dict]:
    selected = set(parse_selected_providers(",".join(selected_providers)))
    results = []
    for provider in PROVIDERS:
        item = {
            "provider": provider, "json": _skipped("model_not_advertised"),
            "sse": _skipped("json_not_passed"),
            "repeat": _skipped("prerequisite_not_passed" if repeat_sender
                               else "separate_acceptance"),
            "restart": _skipped("separate_acceptance"),
        }
        if provider not in selected:
            item["json"] = _skipped("owner_deferred")
            item["sse"] = _skipped("owner_deferred")
            item["repeat"] = _skipped("owner_deferred")
            results.append(item)
            continue
        model = models.get(provider)
        if model:
            try:
                item["json"] = sender(provider, model, False)
            except Exception as error:
                item["json"] = _failed_http_attempt(error)
            if item["json"]["status"] == "passed":
                try:
                    item["sse"] = sender(provider, model, True)
                except Exception as error:
                    item["sse"] = _failed_http_attempt(error)
            if (repeat_sender is not None and item["json"]["status"] == "passed"
                    and item["sse"]["status"] == "passed"):
                try:
                    item["repeat"] = repeat_sender(provider, model)
                except Exception as error:
                    item["repeat"] = _failed_http_attempt(error)
        results.append(item)
    return results


def _get_json(base_url: str, api_key: str, path: str, timeout: int, opener) -> dict:
    req = urllib.request.Request(
        base_url.rstrip("/") + path,
        headers=gateway_headers(api_key, "application/json"),
        method="GET",
    )
    with opener.open(req, timeout=timeout) as response:
        if response.status != 200:
            raise SmokeFailure("invalid_response")
        return _json_document(_read_limited(response))


def _report(phase: str, identity: dict | None = None,
            results: list[dict] | None = None, reason: str | None = None) -> dict:
    report = {
        "schema_version": 1,
        "phase": phase,
        "timestamp_utc": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "identity": identity or {"health": "unverified"},
        "providers": results if results is not None else [
            {"provider": provider, "json": _skipped(reason or "not_opted_in"),
             "sse": _skipped(reason or "not_opted_in"),
             "repeat": _skipped("separate_acceptance"),
             "restart": _skipped("separate_acceptance")}
            for provider in PROVIDERS
        ],
        "session_import_interference": "unknown",
    }
    return report


def execute(
    base_url: str, api_key: str, timeout: int, opener=None,
    selected_providers: tuple[str, ...] = FOCUS_PROVIDERS,
    expected_source_sha: str | None = None,
    repeat: bool = False,
) -> dict:
    # Validate before any network call, even the local read-only preflight.
    parse_selected_providers(",".join(selected_providers))
    if expected_source_sha is not None and (
        not isinstance(expected_source_sha, str)
        or SHA_PATTERN.fullmatch(expected_source_sha) is None
    ):
        raise SmokeFailure("invalid_expected_source_sha")
    validate_canary_target(base_url, api_key, local_no_key=True)
    if timeout < 1 or timeout > 600:
        raise SmokeFailure("invalid_response")
    opener = opener or urllib.request.build_opener(_NoRedirect())
    health = _get_json(base_url, api_key, "/health", timeout, opener)
    identity = _identity(health)
    if identity["health"] != "ok":
        return _report("preflight_failed", identity, reason="gateway_not_ready")
    # A source checkout or image tag is not evidence of the running binary.
    # Refuse synthetic provider sends if the owner supplied an expected
    # revision and the actual compile-time /health.build SHA does not match.
    if expected_source_sha is not None and identity["source_sha"] != expected_source_sha:
        return _report("preflight_failed", identity, reason="source_sha_mismatch")
    models = model_inventory(_get_json(base_url, api_key, "/v1/models", timeout, opener))
    results = run_matrix(
        models, lambda provider, model, stream: _call(
            base_url, api_key, model, provider, stream, timeout, opener
        ), selected_providers,
        repeat_sender=(lambda provider, model: _two_turn_json(
            base_url, api_key, model, provider, timeout, opener
        )) if repeat else None,
    )
    return _report("completed", identity, results)


# Offline incident evidence only. Each attempted intervention starts from a
# separately observed failing state, never an automatic replay of a prompt.
COHORT_CONTROLS = ("ordinary_retry", "matched_delay", "client_restart",
                   "transport_reset", "direct_api")
MAX_COHORT_ROWS = 100
COHORT_STATES = ("client", "gateway", "helper", "transport", "workload",
                 "history", "model", "config")
COHORT_SKIP_REASONS = ("not_authorized", "not_supported", "not_reproduced",
                       "ambiguous_submission", "rate_limited", "challenge",
                       "budget_exhausted", "confounded")
COHORT_OUTCOMES = ("recovered", "failed")
COHORT_STOP_REASONS = ("ambiguous_submission", "rate_limited", "challenge",
                       "budget_exhausted")
COHORT_RUNTIME_ROLES = ("client", "gateway", "helper")
# A ten-year upper bound permits long-lived services but rejects arbitrary
# oversized integers. Uptime is a local monotonic observation, not wall time.
MAX_RUNTIME_UPTIME_MS = 315_576_000_000


def _cohort_uuid(value):
    # Use the same strict canonical UUID boundary as live response headers.
    if not isinstance(value, str) or _request_id({"X-Request-Id": value}) is None:
        raise SmokeFailure("invalid_cohort")
    return value


def _cohort_int(value, maximum=86_400_000):
    if type(value) is not int or not 0 <= value <= maximum:
        raise SmokeFailure("invalid_cohort")
    return value


def _cohort_keys(value, required, optional=()):
    if (not isinstance(value, dict) or not set(required) <= value.keys()
            or not value.keys() <= set(required) | set(optional)):
        raise SmokeFailure("invalid_cohort")


def _cohort_state(value):
    _cohort_keys(value, COHORT_STATES)
    return {key: _cohort_uuid(value[key]) for key in COHORT_STATES}


def _cohort_runtime(value, state, identities):
    _cohort_keys(value, COHORT_RUNTIME_ROLES)
    runtime = {}
    for role in COHORT_RUNTIME_ROLES:
        observation = value[role]
        _cohort_keys(observation, ("build_id", "uptime_ms"))
        build = _cohort_uuid(observation["build_id"])
        uptime = _cohort_int(observation["uptime_ms"], MAX_RUNTIME_UPTIME_MS)
        # Process aliases cannot identify different builds or runtime roles
        # within one evidence collection. Build aliases are not raw versions.
        key = state[role]
        binding = (role, build)
        if key in identities and identities[key] != binding:
            raise SmokeFailure("invalid_cohort")
        identities[key] = binding
        runtime[role] = (build, uptime)
    return runtime


def validate_opencode_cohorts(manifest: dict) -> dict:
    """Validate an owner-prepared, content-free offline incident manifest.

    A validated manifest is not live proof. IDs are locally scoped random
    pseudonyms, except request IDs sourced from actual gateway headers.
    No network, process control or provider requests are performed here.
    """
    _cohort_keys(manifest, ("schema_version", "provider", "source_sha", "rows"))
    if (type(manifest["schema_version"]) is not int
            or manifest["schema_version"] != 1
            or manifest["provider"] not in FOCUS_PROVIDERS
            or not isinstance(manifest["source_sha"], str)
            or SHA_PATTERN.fullmatch(manifest["source_sha"]) is None
            or not isinstance(manifest["rows"], list)
            or not 1 <= len(manifest["rows"]) <= MAX_COHORT_ROWS):
        raise SmokeFailure("invalid_cohort")
    rows = []
    seen = set()
    controls = set()
    restart_delays = []
    matched_delays = []
    stopped = False
    runtime_identities = {}
    for entry in manifest["rows"]:
        _cohort_keys(entry, ("cohort_id", "control", "status"),
                     ("skip_reason", "baseline_request_id", "result_request_id",
                      "before", "after", "delay_ms", "successes",
                      "recurrence_ms", "outcome", "observation_window_ms",
                      "runtime_before", "runtime_after"))
        cohort_id = _cohort_uuid(entry["cohort_id"])
        control = entry["control"]
        status = entry["status"]
        if (cohort_id in seen or control not in COHORT_CONTROLS
                or status not in ("observed", "skipped")):
            raise SmokeFailure("invalid_cohort")
        seen.add(cohort_id)
        if control not in controls and control != COHORT_CONTROLS[len(controls)]:
            raise SmokeFailure("invalid_cohort")
        controls.add(control)
        row = {"cohort_id": cohort_id, "control": control, "status": status}
        if status == "skipped":
            _cohort_keys(entry, ("cohort_id", "control", "status", "skip_reason"))
            if entry["skip_reason"] not in COHORT_SKIP_REASONS:
                raise SmokeFailure("invalid_cohort")
            row["skip_reason"] = entry["skip_reason"]
            stopped = stopped or entry["skip_reason"] in COHORT_STOP_REASONS
            rows.append(row)
            continue
        if stopped:
            raise SmokeFailure("invalid_cohort")
        _cohort_keys(entry, ("cohort_id", "control", "status",
                            "baseline_request_id", "result_request_id",
                            "before", "after", "delay_ms", "successes",
                            "recurrence_ms", "outcome"), ("observation_window_ms",
                            "runtime_before", "runtime_after"))
        baseline = _cohort_uuid(entry["baseline_request_id"])
        result = _cohort_uuid(entry["result_request_id"])
        if baseline == result or baseline in seen or result in seen:
            raise SmokeFailure("invalid_cohort")
        seen.update((baseline, result))
        before = _cohort_state(entry["before"])
        after = _cohort_state(entry["after"])
        changed = {key for key in COHORT_STATES if before[key] != after[key]}
        expected = {
            "ordinary_retry": set(), "matched_delay": set(),
            "client_restart": {"client", "transport"},
            "transport_reset": {"transport"},
            "direct_api": {"client", "transport"},
        }[control]
        delay = _cohort_int(entry["delay_ms"])
        successes = _cohort_int(entry["successes"], 1000)
        recurrence = entry["recurrence_ms"]
        if recurrence is not None:
            recurrence = _cohort_int(recurrence)
        outcome = entry["outcome"]
        window = entry.get("observation_window_ms")
        if "observation_window_ms" in entry:
            window = _cohort_int(window)
        if (outcome not in COHORT_OUTCOMES
                or (outcome == "recovered" and successes == 0)
                or (outcome == "failed" and (successes != 0 or recurrence is not None))
                or (recurrence is not None and window is not None and recurrence > window)):
            raise SmokeFailure("invalid_cohort")
        recurrence_status = (
            "observed" if recurrence is not None else
            "right_censored" if outcome == "recovered" and window is not None else
            "window_unknown" if outcome == "recovered" else "not_applicable"
        )
        # Optional paired measurements strengthen an otherwise alias-only
        # control. Missing observations stay explicit rather than fabricated.
        has_runtime = "runtime_before" in entry
        if has_runtime != ("runtime_after" in entry):
            raise SmokeFailure("invalid_cohort")
        runtime_builds = None
        runtime_status = "not_supplied"
        build_changes = []
        if has_runtime:
            runtime_before = _cohort_runtime(entry["runtime_before"], before,
                                             runtime_identities)
            runtime_after = _cohort_runtime(entry["runtime_after"], after,
                                            runtime_identities)
            for role in COHORT_RUNTIME_ROLES:
                before_build, before_uptime = runtime_before[role]
                after_build, after_uptime = runtime_after[role]
                if before[role] == after[role] and after_uptime < before_uptime:
                    raise SmokeFailure("invalid_cohort")
                if before_build != after_build:
                    build_changes.append(role)
            runtime_builds = tuple(runtime_before[role][0] for role in COHORT_RUNTIME_ROLES)
            # The direct API control intentionally changes client implementation.
            # A different gateway/helper build is never an intended change.
            row["runtime_uptime_ms"] = {
                role: {"before": runtime_before[role][1], "after": runtime_after[role][1]}
                for role in COHORT_RUNTIME_ROLES
            }
        unexpected_build_changes = [
            role for role in build_changes
            if not (control == "direct_api" and role == "client")
        ]
        if has_runtime:
            runtime_status = "confounded" if unexpected_build_changes else "consistent"
        isolated = changed == expected and not unexpected_build_changes
        comparable = (tuple(before[key] for key in ("workload", "history", "model", "config")),
                      runtime_builds is not None, runtime_builds or ())
        if isolated and control == "client_restart":
            restart_delays.append((comparable, delay))
        if isolated and control == "matched_delay":
            matched_delays.append((comparable, delay))
        row.update(baseline_request_id=baseline, result_request_id=result,
                   changed_dimensions=sorted(changed), isolated=isolated,
                   delay_ms=delay, successes=successes, recurrence_ms=recurrence,
                   outcome=outcome, observation_window_ms=window,
                   recurrence_status=recurrence_status, runtime_evidence=runtime_status,
                   changed_build_roles=build_changes)
        rows.append(row)
    # Require baseline and all controls to be explicitly observed or skipped.
    # Missing controls must not silently become successful evidence.
    if controls != set(COHORT_CONTROLS):
        raise SmokeFailure("invalid_cohort")
    # Match each restart with a distinct comparable delay control, not a
    # single convenient delay from a different workload or configuration.
    unmatched = sorted(matched_delays)
    delay_match = bool(restart_delays)
    for comparable, restart in sorted(restart_delays):
        index = next((i for i, (key, delay) in enumerate(unmatched)
                      if key == comparable and abs(delay - restart) <= 250), None)
        if index is None:
            delay_match = False
        else:
            unmatched.pop(index)
    return {"schema_version": 1, "phase": "offline_cohort_validation",
            "provider": manifest["provider"], "source_sha": manifest["source_sha"],
            "rows": rows, "matched_delay_within_250ms": delay_match,
            "live_verified": False, "provider_requests_sent": 0}


def _read_cohort_manifest(path: str) -> dict:
    with open(path, "rb") as source:
        return _json_document(_read_limited(source))


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-url", default=os.environ.get(
        "CHAT_GATEWAY_URL", "http://127.0.0.1:8080"))
    parser.add_argument("--timeout", type=int, default=150)
    parser.add_argument("--execute", action="store_true",
                        help="Explicitly authorize synthetic live requests")
    parser.add_argument("--repeat", action="store_true",
                        help="With --execute, also check a distinct second JSON turn in one conversation")
    parser.add_argument("--expected-source-sha",
                        help="Optional 40-lowercase-hex running binary source SHA; mismatch prevents sends")
    parser.add_argument("--providers", default="chatgpt,metaai",
                        help="Comma-separated explicit provider allowlist (default: chatgpt,metaai)")
    parser.add_argument("--validate-opencode-cohorts", metavar="PATH",
                        help="Validate an offline redacted incident manifest; never send requests")
    args = parser.parse_args()
    if args.validate_opencode_cohorts is not None:
        try:
            if args.execute or args.repeat:
                raise SmokeFailure("invalid_cohort")
            report = validate_opencode_cohorts(_read_cohort_manifest(args.validate_opencode_cohorts))
        except (OSError, ValueError, TypeError, SmokeFailure, RecursionError):
            print(json.dumps({"phase": "offline_cohort_invalid", "provider_requests_sent": 0}))
            return 1
        print(json.dumps(report, sort_keys=True))
        return 0
    try:
        selected = parse_selected_providers(args.providers)
    except SmokeFailure:
        print(json.dumps(_report("preflight_failed", reason="invalid_selection"), sort_keys=True))
        return 1
    if not args.execute:
        print(json.dumps(_report("not_executed"), sort_keys=True))
        return 0
    try:
        report = execute(args.base_url, os.environ.get("CHAT_GATEWAY_API_KEY", ""),
                         args.timeout, selected_providers=selected,
                         expected_source_sha=args.expected_source_sha,
                         repeat=args.repeat)
    except Exception as error:
        # Never reflect upstream error text, URLs, credentials or prompt content.
        report = _report("preflight_failed", reason=_safe_error(error))
    print(json.dumps(report, sort_keys=True))
    return 0 if report["phase"] == "completed" and all(
        item["json"]["status"] == "passed"
        and item["sse"]["status"] == "passed"
        and (not args.repeat or item["repeat"]["status"] == "passed")
        for item in report["providers"] if item["provider"] in selected
    ) else 1


if __name__ == "__main__":
    raise SystemExit(main())
