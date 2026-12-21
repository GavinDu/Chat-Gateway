# Case: lifecycle tracing with request UUID + idempotency-key (2026-12-09)

Live proof for PR #1806 on merged main (`ceb00dfa`, installed build).
Four synthetic probes (authored, no user data) share one client key
`lifecycle-proof-001` to demonstrate cross-retry grouping; a fifth probe
uses an invalid key to prove rejection. Full bodies stored — synthetic only.

## What was proven

- `Idempotency-Key` / `X-Idempotency-Key` echoed as `x-idempotency-key`
  on JSON + SSE responses; invalid key (`bearer secret-token`) ignored
  (no echo) while the request still serves with its gateway `x-request-id`.
- Same key on retry → **new** gateway `x-request-id`, **same**
  `x-idempotency-key` (stateless: correlation, not replay).
- Body correlation: JSON `x_request_id` == `x-request-id` header;
  SSE finish chunk `x_request_id` == header; SSE terminal error chunks
  carry `request_id` too.
- One `chat request lifecycle completed` line per request
  (`requests.log`, IDs truncated): request_id, idempotency_key, model,
  outcome, attempts, pool trail, total_ms. Counted in
  `gateway_chat_lifecycle_total{outcome}` (`metrics.txt`: success=4).

## Failover captured with the new trail

Request `acd22f88` (invalid key → `idempotency_key=None`) shows
in-request failover in one lifecycle line:

- `tried: chatgpt[input_rejected@json_completion], metaai[success@json_completion]`
- ChatGPT rejected the prompt; MetaAI served the same request. This is
  the exact "switch over to next provider" path, now attributable.

Round-robin also visible: the three keyed probes were admitted to
metaai → chatgpt → metaai in turn.

## Files

- `health.json`, `metrics.txt` (incl. `gateway_chat_lifecycle_total`),
  `requests.log` (4 lifecycle + dispatch lines), `capture.txt`.
- `responses/json-keyed.{json,hdrs}` — key echo + body/header ID match.
- `responses/json-retry-same-key.json` — new `x_request_id`, same key.
- `responses/sse-keyed.{sse,hdrs}` — finish-chunk `x_request_id` match.
- `responses/json-invalid-key.json` — served, no key echo.

## Standing note

Opencode does not currently send `Idempotency-Key`; until it does,
cross-retry grouping uses gateway `x-request-id` per attempt plus
`conversation_id`. The gateway side is ready: any client UUID in that
header is validated, logged, echoed, and counted from this build on.
