# OpenCode e2e, 2026-12-15: Build agent on `cg-auto`

Owner-requested end-to-end run. In a fresh OpenCode v2.5.1 session (tmux
`cg`, Build agent, model `chat-gateway/auto`), the owner's real prompt was sent
through the Chat Gateway:

> setup the e2e evidence folder. investigate the current providers and collect
> all the metrics and reques responses concersations in the evidence folder
> for later on question reconstructing

The OpenCode context limit was 24000/4096 tokens (see OPENCODE_OPERATIONS.md).

**Evidence source:** the request-chain audit (docs/REQUEST_AUDIT.md). Every
request below can be reconstructed with
`GET /v1/audit/requests/<request id>`: the request body, the prompt each
provider received, provider error text, partial output, and the bytes the
client got. Conversation content lives only in the owner-only audit
database; this document holds metadata.

## Pass 1: gateway `76c66846` (audit, before fixes)

| Time (UTC) | Request | Kind | Request size | Duration | HTTP | Answered | Trail |
|---|---|---|---|---|---|---|---|
| 13:52:35 | `6f9f0bef` | compaction (previous, oversized session) | 86,468 B | 160.0 s | 424 | no (`delivery_unknown`) | metaai refused at 9.8 s; chatgpt no first content in 150 s |
| 14:02:21 | `c47f076f` | primary | 20,741 B | 150.1 s | 200 + stream error | no (`stream_failed [timeout]`) | chatgpt: first and only content (7,524 B) at 144.2 s, cut at 150.0 s |
| 14:04:53 | `f0110d6e` | primary (OpenCode retry) | 20,741 B | 29.2 s | 400 | no (`refused`) | metaai refused at 4.1 s; chatgpt cooling down; 25 × 1 s pool spin |

Synthetic controls on the same build (UUID-tagged prompts): ChatGPT JSON
answered in 23.2 s; Meta AI SSE answered in 6.0 s.

**Answered: 0 of 3** OpenCode requests (2 in this run, 1 just before it).
OpenCode showed ChatGPT's complete text, then "provider stream failed on
chatgpt [timeout]", then the refusal error. This is the "responded some
results, still stuck and threw errors" symptom.

`/metrics` after the run: `gateway_browser_loop_stalls_total{shard="chatgpt"} 10`,
`gateway_provider_requests_total{provider="chatgpt",outcome="error"} 2`,
`{provider="metaai",outcome="error"} 2`.

No new remote branches appeared during the run. A ChatGPT connector side
effect like the 2026-12-13 one would have shown up as a new branch.

## Findings and fixes

| # | Issue | Root cause | Fix |
|---|---|---|---|
| 1 | #1937 A complete ChatGPT answer was discarded | ChatGPT Thinking took 144 s to produce its first output. The worker (`start.elapsed() > timeout`) and the gateway (`ProgressDeadline`) both cut at `timeout_seconds: 150` from dispatch, 6 s later, before the completion signal | Once content is arriving, allow one completion-idle window past the cap (worker: `completion_idle` + 5 s; gateway: stall cutoff past the cap, so the worker reports first). Stalls and never-started answers fail as before. ChatGPT `timeout_seconds` raised 150 → 300 (same as Meta AI) |
| 2 | #1938 A 25 s spin before the final 400 | `availability_decision` also considered Meta AI, which had already refused this request. Meta AI looked available but the pool skipped it, so the pool slept 1 s, 25 times | Only providers that can still take the request decide the wait, so the pool waits for ChatGPT's real cooldown and lets it try |
| 3 | Lifecycle metric hid failures | `refused` and `delivery_unknown` were counted as `unclassified` | Added both to the bounded outcome vocabulary |
| 4 | Meta AI refuses the Build agent prompt ("blocked by our security system") | A provider safety filter (#1873 family) | Not evaded, by policy. With ChatGPT able to finish (fix 1), `cg-auto` gets an answer |
| 5 | Compaction of the old session (86 KB) | The session was too large: Meta AI refused it, and ChatGPT produced no first output in 150 s | Start new sessions. The 24K context limit keeps compactions small, and the 300 s ChatGPT cap gives Thinking time |

## Pass 2

See below. It was recorded after the fixes were deployed.
