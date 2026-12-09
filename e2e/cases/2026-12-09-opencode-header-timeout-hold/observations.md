# Case: opencode header timeout during long pool holds (2026-12-09)

Same workload as `../2026-12-09-opencode-partial-timeout-no-failover/`
(opencode `cg-auto`, streaming, 9-message/14242-byte prompts, no
idempotency key). The client retried the same prompt for ~30 minutes
(opencode attempts 5/7/9, then `Timed out waiting for response headers`).
No user content stored — metadata, timings, redacted diagnostics only.

## Server-side timeline (lifecycle lines, IDs truncated)

- `18957674`: metaai skipped (cooling), chatgpt `input_rejected` in 23s,
  pool waits 129s. No lifecycle line in window → client gone before terminal.
- `600e0e05`: chatgpt skipped, metaai admitted, TTFT 12.7s, stall,
  `sse_completion` timeout at 62.9s → `outcome=error`, 63.0s total.
- `be453244`: both skipped, waits 76s → metaai skipped again,
  chatgpt `input_rejected` in 6.2s, waits 206s. No terminal in window.
- `b55d22df`: chatgpt skipped, metaai admitted, TTFT 11.2s, stall,
  `sse_completion` timeout at 61.0s → `outcome=error`, 61.1s total.
- `7c917872`: both skipped, waits 3.3s → metaai skipped, chatgpt
  `input_rejected` in 6.0s, waits 282s. No terminal in window.

## Deterministic both-provider failure for this prompt class

- MetaAI: two admissions, both TTFT 11–12s then silence to the ~61–63s
  stall cutoff. Same signature as the 2026-12-08 stall case.
- ChatGPT: four consecutive `input_rejected` at first_stream_event
  (23s, 6.2s, 6.0s + one earlier). Fast rejections on the identical
  14KB prompt point at prompt/shape rejection, not the composer flake
  (which shows 11–23s of `input_fill` retries on short probes that then
  succeed — those still serve: `success=4` in the lifecycle counter).

## Why the client saw "Timed out waiting for response headers"

Two headerless holds, both by design, both exceeded the client's patience:

1. Pre-admission pool waits (129s/76s/206s/282s) send nothing — there is
   no response yet, so no headers.
2. SSE dispatch is gated on the first provider chunk, so response headers
   wait for provider TTFT + admission.

With the local 300s pool budget (raised with the escalation case), the
gateway holds headerless connections for minutes. Opencode does not wait
that long for headers: it kills the request client-side, which also
explains terminals missing for `18957674`/`be453244`/`7c917872` — the
client was already gone. The 429 + `Retry-After` path (the one opencode
honors) is only reached when the budget expires; a 300s budget means it
is almost never reached in time.

## Fix applied with this case (local config.yaml, git-ignored)

- `availability_wait_seconds: 300 → 30`: fail fast with 429 +
  `Retry-After` naming the real cooldown horizon. Escalated backoffs
  (15s → 120s → 300s) still pace retries server-side; the pool budget no
  longer outlasts the client's header patience.
- Kept: absolute per-attempt timeouts, 45s true-silence stall cutoff,
  round-robin rotation.

## Note for the runaway sandbox session

The "set up the e2e evidence folder" task that session was retrying is
already complete in this repo (`e2e/` + cases). The sandbox model could
not reach the Mac paths and rebuilt the task from scratch while its own
long context re-triggered this exact stall. Kill that build; nothing it
was producing needs salvaging.
