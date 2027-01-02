# Debugging Loop

The playbook that localized every failure in the stabilization arc. Follow
it in order; skipping steps is how hours disappear.

## Step 0. Confirm what is actually running

`curl /health` → `build.source_sha` must equal your commit. Twice in this
arc, "reproductions" ran against the old installed image. Until the SHA
matches, all conclusions are void.

## Step 0.5. Start from the request audit

Every request is recorded with its spans, whatever its outcome
([REQUEST_AUDIT.md](../docs/REQUEST_AUDIT.md)). Open
`/v1/audit/requests?limit=50` (add `status=`, `provider=` or `since_ms=`),
then `/v1/audit/requests/<id>` for one request: `attempt_dispatched`,
`attempt_failed {stage, reason}`, `tool_reply`, `tool_nudge`,
`refusal_routing`, `availability_wait` and the trail
(`tried: provider[reason@stage]`) usually name the cause before any log or
probe is needed. `/v1/audit/findings` lists problems already detected.

## Step 1. Classify from `/health`

For each provider read `session_state`, `routable`,
`successful_chat_observed`, `last_session_error`:

| State | Meaning | Next move |
|-------|---------|-----------|
| `unknown`, routable | Fresh / never attempted | Probe it (Step 3) |
| `ready`, success observed | Healthy | If slow, go to Step 2 (latency, not outage) |
| `degraded` + retryable error | Failed attempt, 15s cooldown, half-open retry next | Wait out the cooldown, retry once, then Step 2 |
| `needs_login` | Session expired | Re-login; no code change will help |

## Step 2. Attribute the latency before blaming code

Every completed request logs `queue_ms`, `ttft_ms`, `provider_work_ms`:

- `queue_ms > 0` → gateway contention (permits/pacing). Otherwise the
  gateway contributes milliseconds; **it is not the bottleneck**.
- `ttft` + `provider_work` ≈ total → the time is inside the provider
  (browser automation + page generation). Typical observed: MetaAI ~22s
  (ttft ~5–8s), ChatGPT ~54s (ttft ~27s). This is provider-side and no
  gateway tuning removes it.
- Thin client check: `TTFT ≈ TOTAL` on a `curl` probe means one response,
  no client-side delay. If opencode is slow but direct probes are fast,
  look at the client, not the gateway.

## Step 3. Localize the failing stage from worker boundaries

Each browser attempt emits boundary observations. Read the last boundary
before the error — it names the broken step:

| Boundary / reason | Meaning |
|-------------------|---------|
| `model_selection_failed` | Model picker could not match the requested model. With `model=auto` this was systematic (no UI option is literally named "auto") — fixed by treating `auto` as keep-provider-default. |
| `input_rejected` / `input_dispatch failed` / `draft_not_retained` | Composer ate the prompt (SPA re-render, modal, stuck generation). Page-state flake; check for concurrent traffic first. |
| `operation_gate_deadline` → `provider_busy` | A browser thread's operation gate (30s deadline) was held. ChatGPT, Meta AI, Gemini and Lumo have their own threads by default (`obscura.dedicated_provider_threads`, #1912); remaining providers share one, so a long generation on one of them blocks the rest. Read `browser_setup.operation_gate_ms` on the request audit. |
| `CompletionDeadline` with `last_observed_ms` far behind elapsed | Provider went silent mid-response (observed: 727 bytes by 38s, then 82s of nothing). Stall, not slowness. Read the worker `provider send timed out without terminal response` snapshot: `last_streaming_seen=true` with frozen text = provider-side stall; `false`/absent = terminal-detection gap, not a stall. |
| `page_changed` | Readiness probe ran while the SPA navigated. Retryable by design; the exact-URL binding is a security contract (see development.md §6), not a bug to loosen. |
| `document_denied` (HTTP 403) | Provider bot protection refused the embedded browser. Transient; retry after cooldown. |

Always pull the attempt diagnostics with it: `max_poll_response_count`,
`first_content_seen`, `content_evidence`, `submission_returned`. Content
observed + timeout behaves very differently from nothing observed.

## Step 4. Rule out contention before concluding regression

The gateway was under live user traffic for most of this arc. Before
calling a failure a regression:

1. Check recent volume in the audit — overlapping requests on a
   provider's single slot serialize and trip the 30s gate.
2. Stop probing. Extra probes join the same queue and make everything
   look broken.
3. Retry once in a quiet window. Two identical failures 20 minutes apart
   with heavy traffic between them are two different experiments.

## Step 5. One variable per iteration, metrics every time

Each debugging round changes one thing and records: HTTP code, TTFT/total,
health before/after, and the worker boundary + diagnostics. The arc's
decisive moments all came from comparing two such records (pre-fix 502
at 150s with `max_poll=0` vs post-fix 200 at 54s with `fresh_delta`).
