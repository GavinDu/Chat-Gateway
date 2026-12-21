# Case: pool escalation + failover observed live (2026-12-09)

Follow-up to `../2026-12-08-metaai-stall-long-task/`. Same workload class
(opencode `cg-auto`, 8-message/14KB streaming prompts). No user content
stored — metadata, timings, and redacted diagnostics only.

## What the gateway did, unprompted, on a fresh main checkout

Round-robin rotation engaged on the very first attempt of the window:
request `05af743b` (13:19:17) admitted **chatgpt first** even though
MetaAI was healthy and higher-ranked — impossible under the old
priority-only routing. ChatGPT rejected the prompt at the composer
(`input_rejected`, ~23s of `input_fill` retries); the same request then
failed over to MetaAI, which streamed a stub and stalled
(`sse_completion` timeout at ~63s).

Request `1dadfcd6` (13:20:45, ~2s after the previous terminal): MetaAI
was skipped as still cooling, ChatGPT was admitted and rejected input
again in ~11s. After a 1.3s pool wait, MetaAI was admitted and stalled
again (~62s).

Request `56866fc4` (13:22:03, ~3s later): **both providers skipped**
(metaai cooling from its 13:22:00 stall, chatgpt cooling from its
13:20:56 input rejection). The pool waited the full 30s budget and gave
up with the tried/skipped trail instead of hammering either page.

## Escalation proof in this window

ChatGPT was still non-routable at 13:22:03 — 67 seconds after its
13:20:56 input rejection. A base 15s cooldown would have expired at
13:21:11, so the hold can only be the escalated 120s tier after two
consecutive post-admission failures. The consecutive-failure counter
and the 15s → 120s → 300s ladder work as designed on live traffic.

## Round-robin proof in this window

Request `05af743b` admitted chatgpt before metaai with both providers
healthy and no affinity in play. Under priority-only routing this
cannot happen (metaai is rank head). Counters: 2 chatgpt admissions,
2 metaai admissions across the window — pool members share real load.

## OpenCode interaction observed

Retries arrive every ~2–80s regardless of `Retry-After` hints: the
client does not appear to honor them on the streaming error path
(only the 429 path carries a backoff opencode respects). Consequence:
the pool budget and escalation do the pacing work server-side instead.
The tried/skipped trail (`tried: chatgpt[input_rejected@...]`) names the
failing leg on every terminal response.

## Standing items out of this case

- ChatGPT `input_rejected` three times in ~4 minutes with 11–23s of
  `input_fill` retries each time: composer/page-state flake, not a
  selector miss (composer was found and ready in every attempt).
  Candidate next investigation: draft-retention vs send-button vs
  modal at dispatch time.
- MetaAI stalls at ~20s of streamed content on this prompt class
  remain deterministic; the 75s+ successful long generations on neutral
  prompts show the path works when the provider keeps emitting.

## Local tuning applied with this case (config.yaml, git-ignored)

- `pool_strategy: round_robin` (was already active; verified live above)
- `availability_wait_seconds: 30 → 300`: hold a request up to 5 minutes
  across cooldown + failover cycles instead of failing fast, now that
  escalated cooldowns (120s/300s) exceed the old budget. Worst case a
  single request holds its client ~5 min; opencode has tolerated 90s+
  terminals, and abandoned waits cancel cleanly server-side.
- Kept at default: absolute per-attempt timeouts (metaai 300s local),
  45s idle cutoff (fires only on true post-content silence). Stall
  fail-fast stays; only the pool's patience changed.
