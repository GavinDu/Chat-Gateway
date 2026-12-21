# Case: MetaAI stall on long review task (2026-12-08)

Synthetic prompts are NOT included (user workload); this file holds
metadata only per `e2e/README.md`. No content, prompts, cookies, or full
request IDs.

## Symptom (client-visible)

opencode retry loop on a pinned `metaai/meta-ai` streaming task (~19
messages, large context): `provider stream failed on metaai; partial
response was not committed`, attempts failing for hours, opencode
"Retry due" counting up (observed past attempt 11).

## Signature (gateway-observed, 8 consecutive attempts)

Each attempt: first content at ~17–21s, then silence; the idle cutoff
(last content + 45s) terminates the attempt instead of the 120s absolute
timeout. `queue_ms=0` throughout (no gateway contention).

| req (prefix) | ttft_ms | work_ms | total_ms | content ev/bytes | first→last observed | terminal | outcome |
|---|---|---|---|---|---|---|---|
| 4db4dcda | 6499 | 74863 | 75078 | — | — | CompletionDeadline | error |
| 1ed40822 | 18553 | 69782 | 69890 | — | — | CompletionDeadline | error |
| 17d95907 | 19118 | 70983 | 71012 | — | — | CompletionDeadline | error |
| 08e566f5 | 17074 | 63026 | 67168 | 3 / 48 B | 17.1s → 18.0s | CompletionDeadline | error |
| f020042b | 17772 | 68023 | 68242 | — | — | CompletionDeadline | error |
| 1d679c14 | 18448 | 67713 | 72796 | — | — | CompletionDeadline | error |
| d4e66669 | 21340 | 68642 | 72643 | — | — | CompletionDeadline | error |

Detailed consumer sample (earlier attempt, pre-cutoff build): 30 events,
727 bytes, first 19s, last 38s, elapsed 120s — same shape, burned the full
timeout. Post-cutoff attempts die ~45s after last content instead.

## Analysis

- **Not the opencode↔gateway link.** SSE framing is intact (role chunk,
  deltas, terminal error chunk, `[DONE]`); the gateway observes provider
  silence directly (no content events for 45s while polling continues).
  If the client link were at fault, gateway-side collection would
  complete while the client saw a disconnect — the opposite of what the
  reducer records.
- **Not the selectors.** The same build sustained a 75s streaming
  generation to `[DONE]` on a synthetic long prompt, and a pre-cutoff
  attempt accumulated content for a full 120s — the poll path delivers
  when the page produces. Silence here means the page stopped producing.
- **Deterministic per workload.** Eight consecutive identical signatures
  (stub then silence) on the same 19-message review task; short prompts
  on the same build return 200 in ~22s. This is MetaAI stalling on this
  prompt class, not random flakiness.

## Standing levers (not yet pulled)

1. Route this task class to ChatGPT (independent failure mode; 54s
   completions observed). No code needed — try manually first.
2. Split the prompt (client-side task decomposition).
3. Investigate the MetaAI page DOM during a stall (needs live page
   access) to rule out a render-target the selectors miss.

## Cross-refs

- #1648 (OpenCode sustained-session reliability), #1649 (retry loop)
- #1295 (MetaAI live acceptance), #1732 (ChatGPT epic, ChatGPT side)
- PRs #1790/#1791 (stall cutoff + worker-fallback margin),
  #1788 (pool wait/retry), #1793 (Retry-After)

## Reproducibility

The signature is defined by the table above, not by the workload
content: first content <25s, then zero content events for 45s,
`observed_terminal=CompletionDeadline`. Any long MetaAI stream ending
this way matches this case. Capture method: `bash e2e/collect.sh
e2e/cases/<new>/ [minutes]`, then fill the table from `requests.log`.
