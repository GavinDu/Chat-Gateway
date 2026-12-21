# Case Log: MetaAI/ChatGPT Stabilization Arc (PRs #1787–#1791)

A worked example of the three loops. Times are UTC, December 2026.

## Starting position

MetaAI latency investigated and attributed provider-side
(`queue_ms=0`, ~24s provider work). Two ChatGPT blockers hypothesized:
relay activation deferral and a `page_changed` readiness failure with
`max_poll_response_count=0` / `content_evidence="none"`.

## #1787 — selectors (+ serde bump)

- **Did**: ChatGPT selectors 4→15, MetaAI 3→8 (assistant-scoped,
  originals first); serde_json 1.0.154→1.0.157 for the RUSTSEC advisory
  failing CI identically on `main` (verified via empty
  `git diff origin/main -- Cargo.lock`).
- **Reverted**: same-origin session-readiness loosening — three extension
  security tests require the exact-URL page binding. The `page_changed`
  deferral stays retryable by design.
- **Verified**: chatgpt 200 with content in ~54s (`fresh_delta`, previously
  502 at 150s); metaai stable 200s; full CI + sandbox E2E + merged-main
  E2E + install.

## #1788 — availability-wait pool

- **Did**: when a pool pass admits nothing, hold up to
  `availability_wait_seconds` (default 30) and re-pass in rank order;
  `time_until_routable` never claims the half-open slot; historical
  429/502 mapping preserved on exhaustion.
- **Verified**: unit + scripted tests (15s wait-then-200; login-gated
  instant 502); 58/58 router suite untouched via legacy zero-wait
  fixtures; live logs showed the pool waiting out 6.8–15s cooldowns and
  re-passing as designed.

## #1789 — `auto` model routing

- **Found live**: every `auto` request died in `model_selection`
  (`last_stage=model_selection`, `submission_returned=false`) because
  `select_model` searched provider UIs for an option literally named
  "auto" — the pool could never engage.
- **Did**: `auto` no-ops model selection (keep provider default); pinned
  unknown models still fail closed. One file, one test (0.02s).
- **Verified**: `auto` 200 via rank-head MetaAI in ~22s.

## #1790/#1791 — stall cutoff and its race

- **Found live**: six consecutive MetaAI streaming attempts burned the
  full 120s each — first content 19s, 727 bytes by 38s, silence to
  `CompletionDeadline`. A provider stall, not slowness.
- **Did (#1790)**: idle-aware deadline (absolute cap + `completion_idle`
  cutoff after first content) for streaming and JSON paths.
- **Caught live (#1791)**: the 15s gateway cutoff raced the worker's own
  ~15s stable-text fallback and killed healthy ~22s responses at
  ttft+15s — twice, on trivial prompts. Fixed with a 30s
  `STALL_CUTOFF_MARGIN` so the worker always wins healthy responses;
  the gateway only fires on true stalls.
- **Verified**: trivial probes back to 200 at ~22s; scripted stall fails
  in ~30s instead of 120s with content preserved.

## Standing observations (not yet fixed)

- The single global browser operation gate serializes all providers;
  long generations block everything behind a 30s deadline. Pooling
  covers cooldowns, not concurrency.
- ChatGPT composer input (`input_rejected`/`draft_not_retained`) flakes
  under page-state churn; it recovered without code changes, but it is
  the next stabilization target after MetaAI.
- A 19KB-context review task stalls MetaAI deterministically past any
  timeout tuning — prompt sizing (or a different provider for long
  tasks) is the remaining lever, not gateway timing.
