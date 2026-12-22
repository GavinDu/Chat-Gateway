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

## Pass 2: gateway `1e8007a5` (fixes #1937, #1938, ChatGPT cap 300 s)

This was a fresh OpenCode session with the same agent, model and prompt.

| Time (UTC) | Request | Kind | Request size | Duration | HTTP | Answered | Trail |
|---|---|---|---|---|---|---|---|
| 14:19:48 | `ccdab28b` | primary | 20,741 B | 198.7 s | 502 | no (`error`) | metaai refused at 4.2 s; chatgpt dispatched at 4.3 s, no content, then "failed to produce a reply" at 198.7 s |
| 14:23:07 | `1dcba069` | primary (OpenCode retry) | 20,741 B | 10.8 s | none (`client_disconnected`) | no | chatgpt cooling down (skipped); metaai refused at 4.5 s; one cooldown wait, not a spin (#1938 fix confirmed); the operator interrupted it before it reached ChatGPT |

**Answered: 0 of 2.**

**ChatGPT connector side effect (#1872).** While `ccdab28b` was running,
ChatGPT's own agent treated the Build prompt as a task for itself. Using
the GitHub connector linked to the owner's ChatGPT account, it pushed branch
`feat/e2e-evidence-collector` (7 commits, 14:22:17–14:23:04 UTC) to the real
repository. No PR was opened and `main` was untouched. The ChatGPT page
returned no reply text, so the gateway reported a provider failure (502).
This matches the 2026-12-13 incident. The OpenCode turn was interrupted to
stop further retries.

The #1937 fix was not exercised: ChatGPT produced no reply content this time.

## Conclusions

1. **Duration and delivery.** All 5 OpenCode Build-agent requests across both
   passes went unanswered: 4 got an error response (150–199 s for ChatGPT
   attempts, 29 s for the refusal), and 1 was cancelled by the client. Synthetic
   controls answered: ChatGPT in 23 s, Meta AI in 6 s. The audit closed every
   request with a status; none was left without a record.
2. **This prompt cannot be served by `cg-auto` as is.** Meta AI refuses the
   Build agent prompt every time (safety filter). ChatGPT treats it as a task
   for its own agent and connectors instead of answering it, which has a
   real-world side effect on the repository.
3. **Gateway fixes shipped from this e2e:** #1937 (a complete answer was
   discarded at the cap), #1938 (pool spin after a refusal), and labelled
   lifecycle outcomes.
4. **Remaining work:** #1872 (connector side effects: disable connectors in
   the ChatGPT account, or use the tool-less `gateway` agent), and #1933
   (ChatGPT failure detail).

## Pass 3 (owner-run, gateway `e446ee51`)

The owner re-ran the same prompt in OpenCode Build / `cg-auto` and compared
the result with each provider's own web answer.

| Request | Duration | Delivered | What happened |
|---|---|---|---|
| `a10b40dc` | 57.5 s | no, HTTP 502 | Meta AI document denied at 15.2 s; ChatGPT failed at 41.8 s with 0 content bytes while its web UI showed a complete answer |
| `43d02e93` (OpenCode retry) | 61.9 s | 196 B, reported as success | ChatGPT cooling and skipped; Meta AI's pre-tool narration delivered, its real ~2.5 KB answer dropped |

Root causes, from the audit records and the owner-private raw capture:

- **Meta AI (#1942).** Agent turn with tool calls. The narration rendered in
  the page was streamed first; the authoritative WebSocket reply arrived
  ~20 s later and did not continue it, so every update was rejected and only
  the narration fragment was flushed as complete. Fixed in PR #1943: the
  reply is streamed after the already-sent narration.
- **ChatGPT, 30 s cut (#1944).** The embedded browser's stealth HTTP client
  had a 30 s total timeout covering the body: every ChatGPT reply stream was
  cut and resumed every ~30 s (seen in all captured runs). Fixed in PR #1945
  (vendor correction: connect + per-read idle timeout).
- **ChatGPT, DIL render failure (#1933).** ChatGPT's rich-markup (DIL) answer
  renderer intermittently fails in the embedded browser and the page shows
  only "This response couldn’t load"; the gateway read that as a provider
  failure. It also happened without a cut (synthetic probe, 32 s). Fixed in
  PR #1946: the attempt decodes ChatGPT's own conversation stream and delivers
  its final answer when the page cannot render it.

Post-fix synthetic check (gateway `9141c679`): a 37.7 KB ChatGPT answer
streamed for 50 s and was delivered (HTTP 200). The render-failure fallback
is covered by unit tests and awaits a live occurrence (#1933 stays open).

## Pass 4 (synthetic, gateway `b6258b80`, 2026-12-16)

A two-turn OpenCode v2.5.1 Build session on `chat-gateway/auto`, with a
UUID-tagged, question-only prompt (no tools, no actions):

| Request | Duration | Served by | Result |
|---|---|---|---|
| `3100c64a` | 27.4 s | ChatGPT (21 KB Build prompt) | correct answer and tag, reference `chatgpt-sb298d49d-r3100c64a` |
| `95406cea` | 9.8 s | Meta AI | correct recall of turn 1 across providers, reference `metaai-s5d27a1ea-r95406cea` |

Both turns returned HTTP 200 with no retries. Neither provider refused or
broke off, so the refusal-aware routing, the longer refusal wait and the
follow-up from #1951 / PR #1952 were not needed. They are covered by
router tests and wait for a live occurrence (audit spans `refusal_routing`
and `follow_up`).
