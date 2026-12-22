# Provider investigation matrix

Adapter support is not the same as runtime enablement or live verification. Refresh this matrix from the running instance's `/health` and configured provider names for every investigation window.

| Provider ID | Adapter exists | Current investigation disposition | Runtime state | Evidence status |
|---|---:|---|---|---|
| `chatgpt` | yes | In scope | Capture from live `/health` | Live OpenCode agent runs recorded in the request audit since 2026-12-18 |
| `metaai` | yes | In scope | Capture from live `/health` | Live OpenCode agent runs recorded in the request audit since 2026-12-20; code-block extraction fixed in #1817 |
| `claude` | yes | Deferred | Do not probe without scope change | Not collected |
| `gemini` | yes | Deferred | Do not probe without scope change | Not collected |
| `grok` | yes | Deferred | Do not probe without scope change | Not collected |
| `manus` | yes | Deferred | Do not probe without scope change | Not collected |
| `mistral` | yes | Deferred | Do not probe without scope change | Not collected |
| `perplexity` | yes | Deferred | Do not probe without scope change | Not collected |
| `qwen` | yes | Deferred | Do not probe without scope change | Not collected |

## Required per-provider observations

- Session state, routability, successful-chat-observed and last safe error category.
- Configured model names and selected model (no secrets/config dump).
- Request count, attempts, retries, failovers, successes, errors and timeout phase.
- Queue wait, provider page-lock wait, provider TTFT, provider work, completion tail and total duration.
- Input/output byte counts, message/part counts, SSE event counts, first/last delta and terminal marker.
- Content-part inventory: text, code, attachment, image, tool/citation/other.
- Source-versus-gateway discrepancies and reconstruction confidence.

## Status vocabulary

Use only: `not_run`, `running`, `passed`, `failed`, `blocked`, `deferred`. A provider is not `passed` until source-to-gateway completeness is verified, not merely because the HTTP request completed.
