# Case: pool verification, both providers serving + auto identity (2026-12-09)

Follow-up to `../2026-12-08-metaai-stall-long-task/`. Gateway build
`8b628e8c` (pool wait/retry, stall cutoff + margin, Retry-After,
tried/skipped attribution, serving identity, metaai 300s cap).
No user content stored — synthetic `Reply with only: ...` probes.

## Results (installed release, quiet window, spaced probes)

| # | model request | HTTP | body.model | content | TTFT/total | provider work |
|---|---|---|---|---|---|---|
| 1 | `gpt-4o` (pinned) | 200 | gpt-4o | pool-member-check | 56.1s | ~54s |
| 2 | `metaai/meta-ai` (pinned) | 200 | metaai/meta-ai | pool-member-check-2 | 22.9s | ~21s |
| 3 | `auto` | 200 | **metaai/meta-ai** | pool-member-check-3 | 21.4s | ~21s |

`auto` headers: `x-gateway-provider: metaai`,
`x-gateway-model: metaai/meta-ai` (previously echoed bare `auto`).

## Health after round

- metaai: ready / routable / success-observed, no error
- chatgpt: ready / routable / success-observed, no error

## Interpretation

- Both providers serve independently on the current build.
- `auto` resolves to the rank head (MetaAI, priority 2) and reports the
  serving identity in body + headers — pool attribution works end to end.
- ChatGPT is reachable only via `auto` (or pinned `gpt-*`); an opencode
  config pinned to `metaai/meta-ai` can never route to it. See the
  client-side entry below.

## Client-side requirement (opencode)

`~/.config/opencode/opencode.jsonc` pins `"modelID": "metaai/meta-ai"`.
To pool, add an `auto` model entry and select it:

```json
"model": "chat-gateway/auto",
"models": {
  "metaai": { "... unchanged ..." },
  "auto": {
    "name": "cg-auto",
    "modelID": "auto",
    "capabilities": { "tools": false, "input": ["text", "image"], "output": ["text"] },
    "body": { "stream": true }
  }
}
```

Rank order applies per request (MetaAI first; ChatGPT on failure or
while MetaAI cools down), with automatic failback. Mid-stream stalls
cannot fail over (stream already started) — they fail fast with
`Retry-After`, and the client should honor it before retrying.
