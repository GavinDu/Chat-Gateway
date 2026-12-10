# Case: markdown holdback validation live (2026-12-10)

Validates PR #1809 on merged main (`a34f1188`, installed build). Three
synthetic probes (authored, no user data) against `metaai/meta-ai`.
Full bodies stored — synthetic only.

## Result

| probe | shape | result |
|---|---|---|
| `json-short` | 142B prompt, JSON | 200 in 28s, 42B answer, `success`, persisted |
| `sse-tutorial` | markdown tutorial prompt, SSE | 200 in 37s, 1432B across 7 frames, `[DONE]`, no error |
| `sse-longform-15kb` | 9 msgs / 15428B (the failing class), SSE | 200 in 116s, 5979B across 10 frames, `[DONE]`, no error |

The long-form probe is the verdict: the 9-message/~15KB class that died
deterministically at ~61–63s with `sse_completion` timeout (cases
`2026-12-08-metaai-stall-long-task`,
`2026-12-09-opencode-partial-timeout-no-failover`,
`2026-12-09-opencode-header-timeout-hold`) now completes at 116s with
coherent head-to-tail content (title → conclusion, no truncation).
Lifecycle lines in `requests.log`: 3× `outcome=success`, TTFT 5.8–8.2s.

## Caveat (honest)

MetaAI's extracted page text strips markdown formatting, so none of the
live replies contain literal `**`/fence markers — the rewrite path
cannot be forced deterministically from outside. Mechanism proof lives
in the unit tests (`response_delta_tracker_tests`: markdown rewrite →
absorbed with byte-exact reconstruction, sealed rewrite → still
rejected + counted, flush completeness). What live traffic proves: the
previously-doomed workload completes, the 45s cutoff never fires
falsely across 116s of generation, and turns persist.

## Files

- `health.json`, `metrics.txt`, `requests.log` (3 lifecycle lines), `capture.txt`.
- `responses/json-short.json` — small answer incl. body `x_request_id`.
- `responses/sse-tutorial.sse` — 1432B tutorial, finish-chunk `x_request_id`.
- `responses/sse-longform-15kb.{request.json,sse,txt}` — prompt shape,
  raw stream, assembled text (5979B).
