# Case: opencode partial / timeout / truncation / no-failover (2026-12-09)

Follow-up to `../2026-12-09-pool-escalation-live/`. Same workload class
(opencode `cg-auto`, streaming, ~8-message prompts). Reconstructs the four
reported symptoms from gateway-side evidence only.

No user content stored — metadata, timings, redacted diagnostics, and
synthetic probe bodies only (see `e2e/README.md` sanitization policy).

## Deployment under test

- Running build: `5f772ae1` (`2.0.0-obscura-native`), matches `main` HEAD
  at capture time. Container restarted 13:40:18Z (fresh `restart`), so
  `requests.log` (pre-probe window) is empty by construction — noted in
  `capture.txt` window. Post-probe evidence in `requests-after.log`.
- Local `config.yaml` (git-ignored): `pool_strategy: round_robin`,
  `availability_wait_seconds: 300`, metaai `timeout_seconds: 300`,
  `completion_idle_ms: 15000` (+30s worker-fallback margin = 45s true-silence cutoff).
- Providers inventoried (8): only `metaai` + `chatgpt` enabled/routable.
  `qwen/claude/gemini/grok/mistral/perplexity` disabled → `routable: false`.
  Pre-probe `health.json`: both enabled providers `unknown`/routable/no-success
  (fresh restart, no traffic yet). Post-probe `health-after.json`: both
  `ready`/routable/success-observed.

## Synthetic probes (this case, full bodies stored — authored, no user data)

| probe | model field | serving provider (body + `x-gateway-provider`) | HTTP | TTFT | total | outcome |
|---|---|---|---|---|---:|---|
| `metaai-pinned` | `metaai/meta-ai` | `metaai/meta-ai` / `metaai` | 200 | 23.4s | 23.4s | success, content `probe-metaai-pinned` |
| `chatgpt-pinned` | `chatgpt/gpt` | `chatgpt/gpt` / `chatgpt` | 200 | 54.5s | 54.5s | success, content `probe-chatgpt-pinned` |
| `auto` | `auto` | `metaai/meta-ai` / `metaai` | 200 | 21.3s | 21.3s | success, content `probe-auto` |

Gateway-side completions (`requests-after.log`, IDs truncated to 8 chars):

- `d969e226` metaai queue 0 / ttft 6.3s / work 23.3s / total 23.4s success
- `a68f035c` chatgpt queue 0 / ttft 27.7s / work 54.4s / total 54.5s success
- `91b2c488` metaai queue 0 / ttft 4.7s / work 21.2s / total 21.3s success

Conclusion: both providers serve end-to-end right now. Failures are
workload-dependent, not a dead provider.

## Mapping the 4 reported symptoms

### 1) Partial data — "partial response was not committed"

Opencode's message is client-side: when the gateway terminates a stream
with an error, opencode discards the partial chunks. The gateway never
commits partial content on error paths — only `success` responses carry
a committed body. Prior window proof (`../2026-12-09-pool-escalation-live/`):
request `05af743b` streamed a MetaAI stub then stalled; terminal was
`outcome="error"`, so opencode correctly reports partial-not-committed.
This is working as designed; the fix is at the stall source, not the
commit rule.

### 2) Timeout before the provider responds

Two distinct timeouts, often conflated:

- **Stall cutoff (gateway)**: fires only on true silence — 15s
  `completion_idle_ms` + 30s worker-fallback margin ≈ 45s without bytes.
  Prior window: MetaAI emitted ~190 bytes by ~16s then silence to ~62s
  (`sse_completion` timeout). Healthy probes here show TTFT 4–27s and
  steady emission to completion — no cutoff.
- **Opencode retry clock**: observed retries at ~1m26s / ~2m43s in the
  reported session. The gateway absolute cap is 300s and the pool budget
  is 300s, so neither fires first on these timings — the client gives up
  (and retries) before the gateway would.

### 3) Not entire content from provider

Matches the MetaAI stall signature on long prompts: a short stub
(~56–727 content bytes by ~20–38s) then silence until the stall cutoff.
Prior window: 10 content events / 190 bytes, first byte 12.2s, last 16.7s,
terminal at 61–62s with `no_terminal_observed`. Neutral short prompts
(this case, 3/3 success) complete fully — the path works when the
provider keeps emitting. Signal is prompt-class-dependent provider stall,
not a gateway truncation.

### 4) Not switching over to next provider

Failover **does** happen within a request when the pool admits a second
provider. Prior window request `05af743b`: chatgpt admitted first
(round-robin), `input_rejected` at the composer after ~23s of
`input_fill` retries, then MetaAI admitted in the same request.
What looks like "no failover" is the escalation + cooldown interaction:

- Consecutive post-admission failures escalate cooldown 15s → 120s →
  300s cap. Prior window: chatgpt still skipped 67s after its last
  `input_rejected` — impossible under the base 15s, proving the 120s tier.
- Request `56866fc4`: both providers skipped (metaai cooling from its
  13:22:00 stall, chatgpt from 13:20:56 rejection); pool waited the full
  budget and returned the tried/skipped trail instead of hammering pages.
- Opencode retries every ~2–80s regardless of `Retry-After` (only the
  429 path carries a backoff it honors), so rapid retries land inside
  the cooldown and see `candidate_skipped` again.

Single global browser operation gate additionally serializes providers
(one 30s queue deadline), so a 60s+ MetaAI stream blocks a ChatGPT
attempt independent of pool logic.

## Files (reconstruction order)

1. `capture.txt` — window + origin (note: post-restart, pre-probe empty).
2. `health.json` → `health-after.json` — unknown→ready transition proves probes served.
3. `metrics.txt` → `metrics-after.txt` — counters/histograms, provider + gateway series.
4. `requests-after.log` — 3 correlated completion lines (truncated IDs).
5. `responses/{metaai-pinned,chatgpt-pinned,auto}.{json,hdrs}` — synthetic full bodies + serving-identity headers.
6. `../2026-12-09-pool-escalation-live/` — the failure-window counterpart (failover + escalation + stall signatures with request IDs `05af743b`/`1dadfcd6`/`56866fc4`).

## Standing next steps (not done here)

- ChatGPT `input_rejected` flake (11–23s `input_fill` retries, composer
  found+ready): needs DOM-level draft-validation diagnostics at dispatch.
- MetaAI long-prompt stall determinism: needs worker stall snapshot at
  next occurrence (armed in #1801/#1802) + prompt-class isolation.
- Opencode client timeout / Retry-After honoring on the streaming error
  path is client-side; gateway already advertises honest horizons (429 +
  `Retry-After`, tried/skipped trail with reasons/stages).
