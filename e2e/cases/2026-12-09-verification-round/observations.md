# Case: post-#1798 verification round, both providers + auto (2026-12-09)

Synthetic probes only (`Reply with only: verify-round-N`); no user content
stored. Full bodies kept because the prompts are synthetic and the
responses contain no account data.

## Probes (installed build b7e279a5, quiet window, spaced)

| # | request model | HTTP | body.model | content | TTFT/total | outcome |
|---|---|---|---|---|---|---|
| 1 | metaai/meta-ai (pinned) | 200 | metaai/meta-ai | verify-round-1 | 46.5s / 46.5s | success (includes ~pool wait through pre-existing cooldown) |
| 2 | gpt-4o (pinned) | **429** | — | — | 30.0s / 30.1s | `provider_unavailable` + tried trail + `Retry-After: 15` |
| 3 | auto | 200 | **metaai/meta-ai** | verify-round-3 | 22.7s / 22.7s | served by rank head; `x-gateway-provider: metaai` |

Probe 2 body (verbatim, new #1798 format):
`all configured providers failed (tried: chatgpt[input_rejected@json_completion]); check provider session status`

## What this proves live

- **Tried-trail + 429 contract works end to end**: a pool exhaustion with known recovery now returns 429 with the failing provider, its stable reason code, and the stage — plus `Retry-After` — instead of an opaque 502.
- **Serving identity works**: `auto` echoes `metaai/meta-ai` in the body and `x-gateway-provider: metaai` in headers.
- **ChatGPT input flake recurred** (`input_rejected` at `json_completion`, twice in a row on this build after earlier 200s): the composer rejected the draft on a page that served successfully hours before. Page-state flake, not a regression — no merged change touches the input path, and the same code path served 200 + content earlier the same day.
- Pool wait, stall cutoff, and failback all behaved per spec across the round (metaai probe absorbed a cooldown then succeeded; auto routed around the cooling ChatGPT).

## Files

- `responses/metaai-pinned.{json,headers,timing}` — 200, exact content
- `responses/chatgpt-pinned.{json,headers,timing}` — 429 + tried trail + Retry-After
- `responses/auto.{json,headers,timing}` — 200 via metaai with identity
- `health.json` / `health-after.json`, `metrics.txt` / `metrics-after.txt`, `requests.log`, `capture.txt`, `collect.sh` output

## Follow-ups

- ChatGPT `input_rejected` recurrence is the standing provider-stability item: needs DOM-level draft-validation detail at failure time (retention vs send-button vs modal), which the current `input_rejected` category cannot distinguish.
- No reinstall related to this case (observational only).
